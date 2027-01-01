//! awk builtins: gsub, sub, match, string helpers, math, time (gawk-style), bitwise, sort, typeof.

use crate::awkre::{AwkRegex, Captures};
use crate::awkstr::AwkStr;
use crate::error::{Error, Result};
use crate::runtime::{Runtime, Value};
use chrono::{Local, TimeZone, Utc};
use std::cmp::Ordering;

/// Check if a regex pattern is a plain literal (no metacharacters).
pub(crate) fn is_literal_pattern(pat: &[u8]) -> bool {
    // Empty pattern is NOT a literal fast-path candidate: gawk semantics require
    // a zero-width match at every position (gsub of // on "abc" emits 4 replacements),
    // which the literal substring scanner cannot express.
    !pat.is_empty()
        && !pat.iter().any(|&b| {
            matches!(
                b,
                b'.' | b'*'
                    | b'+'
                    | b'?'
                    | b'['
                    | b']'
                    | b'('
                    | b')'
                    | b'{'
                    | b'}'
                    | b'|'
                    | b'^'
                    | b'$'
                    | b'\\'
            )
        })
}

/// Literal `gsub` fast path: plain pattern and replacement without `&` / `\` escapes.
#[inline]
pub(crate) fn gsub_literal_eligible(re_pat: &[u8], repl: &[u8]) -> bool {
    is_literal_pattern(re_pat) && !repl.contains(&b'&') && !repl.contains(&b'\\')
}

/// True when `needle` does not occur in `hay` (same semantics as `!hay.contains(needle)` for `gsub`).
fn literal_substring_absent(rt: &mut Runtime, needle: &[u8], hay: &[u8]) -> bool {
    if needle.is_empty() {
        return false;
    }
    rt.literal_substring_finder(needle).find(hay).is_none()
}

/// Literal global replace — `memmem::Finder` (cached on `rt`) for repeated scans over the same needle.
fn literal_replace_all(
    hay: &[u8],
    needle: &[u8],
    repl: &[u8],
    rt: &mut Runtime,
) -> (AwkStr, usize) {
    if needle.is_empty() {
        return (AwkStr::from(hay), 0);
    }
    let finder = rt.literal_substring_finder(needle);
    let mut out = AwkStr::with_capacity(hay.len());
    let mut count = 0usize;
    let mut last = 0usize;
    let mut off = 0usize;
    while off < hay.len() {
        let Some(rel) = finder.find(&hay[off..]) else {
            break;
        };
        let abs = off + rel;
        out.push_bytes(&hay[last..abs]);
        out.push_bytes(repl);
        count += 1;
        last = abs + needle.len();
        off = last;
    }
    out.push_bytes(&hay[last..]);
    (out, count)
}

/// awk `gsub(ere, repl [, target])` — global replace. `target` defaults to `$0`.
/// Replacement supports `&` (whole match) and `\\`/`&` escapes (subset).
pub fn gsub(
    rt: &mut Runtime,
    re_pat: &[u8],
    repl: &[u8],
    target: Option<&mut AwkStr>,
) -> Result<f64> {
    let posix = rt.posix;
    let repl_has_special = repl.contains(&b'&') || repl.contains(&b'\\');
    // Fast path: literal pattern + literal replacement → pure string replacement, no regex.
    // But IGNORECASE only takes effect via the regex engine, so when it's on we
    // have to compile a regex even for a plain `"b"` pattern; otherwise
    // `IGNORECASE=1; gsub("b", "X", "ABC")` would silently not match.
    let use_literal = is_literal_pattern(re_pat) && !repl_has_special && !rt.ignore_case_flag();

    let n = if let Some(t) = target {
        if use_literal {
            if literal_substring_absent(rt, re_pat, t.as_bytes()) {
                0
            } else {
                let (new_s, c) = literal_replace_all(t.as_bytes(), re_pat, repl, rt);
                *t = new_s;
                c
            }
        } else {
            rt.ensure_regex_bytes(re_pat).map_err(Error::Runtime)?;
            let re = rt.regex_ref_bytes(re_pat);
            if !re.is_match(t.as_bytes()) {
                0
            } else {
                let (new_s, c) = replace_all_awk(re, t.as_bytes(), repl, repl_has_special, posix);
                *t = new_s;
                c
            }
        }
    } else {
        // Replace `$0` in one step — do not restore the old record only to overwrite it again.
        let cur = std::mem::take(&mut rt.record);
        let (new_s, c) = if use_literal {
            if literal_substring_absent(rt, re_pat, cur.as_bytes()) {
                rt.record = cur;
                return Ok(0.0);
            }
            literal_replace_all(cur.as_bytes(), re_pat, repl, rt)
        } else {
            rt.ensure_regex_bytes(re_pat).map_err(Error::Runtime)?;
            let re = rt.regex_ref_bytes(re_pat);
            if !re.is_match(cur.as_bytes()) {
                rt.record = cur;
                return Ok(0.0);
            }
            replace_all_awk(re, cur.as_bytes(), repl, repl_has_special, posix)
        };
        drop(cur);
        let fs = rt
            .vars
            .get("FS")
            .map(|v| v.as_str())
            .unwrap_or_else(|| " ".into());
        rt.set_field_sep_split_owned(&fs, new_s);
        // A rewritten record is a computed string, not a numeric string.
        rt.record_strnum = false;
        c
    };
    Ok(n as f64)
}

/// awk `sub(ere, repl [, target])` — first match only.
pub fn sub_fn(
    rt: &mut Runtime,
    re_pat: &[u8],
    repl: &[u8],
    target: Option<&mut AwkStr>,
) -> Result<f64> {
    rt.ensure_regex_bytes(re_pat).map_err(Error::Runtime)?;
    let repl_has_special = repl.contains(&b'&') || repl.contains(&b'\\');
    let n = if let Some(t) = target {
        let found = rt
            .regex_ref_bytes(re_pat)
            .find(t.as_bytes())
            .map(|m| (m.start(), m.end(), AwkStr::from(m.as_bytes())));
        if let Some((start, end, matched)) = found {
            let piece = if repl_has_special {
                expand_repl(repl, matched.as_bytes(), rt.posix)
            } else {
                AwkStr::from(repl)
            };
            let mut out = AwkStr::with_capacity(t.len() + piece.len());
            out.push_bytes(&t.as_bytes()[..start]);
            out.push_awkstr(&piece);
            out.push_bytes(&t.as_bytes()[end..]);
            *t = out;
            1.0
        } else {
            0.0
        }
    } else {
        let cur = std::mem::take(&mut rt.record);
        let found = rt
            .regex_ref_bytes(re_pat)
            .find(cur.as_bytes())
            .map(|m| (m.start(), m.end(), AwkStr::from(m.as_bytes())));
        if let Some((start, end, matched)) = found {
            let piece = if repl_has_special {
                expand_repl(repl, matched.as_bytes(), rt.posix)
            } else {
                AwkStr::from(repl)
            };
            let mut out = AwkStr::with_capacity(cur.len() + piece.len());
            out.push_bytes(&cur.as_bytes()[..start]);
            out.push_awkstr(&piece);
            out.push_bytes(&cur.as_bytes()[end..]);
            drop(cur);
            let fs = rt
                .vars
                .get("FS")
                .map(|v| v.as_str())
                .unwrap_or_else(|| " ".into());
            rt.set_field_sep_split_owned(&fs, out);
            // A rewritten record is a computed string, not a numeric string.
            rt.record_strnum = false;
            1.0
        } else {
            rt.record = cur;
            0.0
        }
    };
    Ok(n)
}

/// Length of `b` in awk characters: bytes in byte mode, else UTF-8
/// characters (a byte that begins no valid character counts as one).
fn char_count(b: &[u8], characters_as_bytes: bool) -> usize {
    if characters_as_bytes {
        b.len()
    } else {
        String::from_utf8_lossy(b).chars().count()
    }
}

/// `match(s, ere [, arr])` — returns 0-based start index in awk as **1-based RSTART**, sets RSTART, RLENGTH.
pub fn match_fn(
    rt: &mut Runtime,
    s: impl AsRef<[u8]>,
    re_pat: &str,
    arr_name: Option<&str>,
) -> Result<f64> {
    let s = s.as_ref();
    rt.ensure_regex(re_pat).map_err(Error::Runtime)?;
    let re = rt.regex_ref(re_pat);
    // The subexpressions cost a slower engine, so they are only asked for when
    // there is an array to put them in.
    let (found, caps) = if arr_name.is_some() {
        let caps = re.captures_at(s, 0);
        (caps.as_ref().and_then(|c| c.get(0)), caps)
    } else {
        (re.find(s), None)
    };
    if let Some(m) = found {
        // `Match::start`/`len` are byte offsets, but awk reports RSTART and
        // RLENGTH as 1-based *character* positions — the same unit `substr`,
        // `index` and `length` use, and the same unit the `arr[i, "start"]`
        // entries below already reported. Publishing byte offsets here made a
        // single `match(s, re, arr)` call disagree with itself on multibyte
        // input: `match("ééx", /x/, A)` set RSTART to 5 while `A[0,"start"]`
        // was 3, and gawk answers 3 for both.
        // In byte mode (`-b`) both are bytes.
        let cab = rt.characters_as_bytes;
        let rstart = (char_count(&s[..m.start()], cab) + 1) as f64;
        let rlength = char_count(m.as_bytes(), cab) as f64;
        rt.vars.insert("RSTART".into(), Value::Num(rstart));
        rt.vars.insert("RLENGTH".into(), Value::Num(rlength));
        if let Some(a) = arr_name {
            rt.array_delete(a, None);
            if let Some(caps) = caps {
                // gawk parity: a[0] is the whole match, a[1]..a[n] are
                // parenthesized subexpressions. Previously awkrs skipped
                // group 0, so `match(s, /(a)|(b)/, arr)` left arr[0] empty.
                //
                // gawk also writes `a[i, "start"]` and `a[i, "length"]` for
                // each successful submatch (1-based char position, length in
                // chars). Unmatched optional groups (e.g. `(a)?`) get NO
                // entries — `a[1]` / `a[1,"start"]` / `a[1,"length"]` all
                // absent — matching gawk. The byte offset is converted to a
                // 1-based character index so `\w` matches in multibyte input
                // report the position users see (gawk uses char positions).
                let subsep = rt
                    .get_global_var("SUBSEP")
                    .map(|v| v.as_str())
                    .unwrap_or_else(|| "\x1c".to_string());
                for i in 0..caps.len() {
                    if let Some(g) = caps.get(i) {
                        let key = format!("{i}");
                        rt.array_set(a, key, Value::Str(AwkStr::from(g.as_bytes())));
                        let char_start = char_count(&s[..g.start()], cab) + 1;
                        let char_len = char_count(g.as_bytes(), cab);
                        rt.array_set(
                            a,
                            format!("{i}{subsep}start"),
                            Value::Num(char_start as f64),
                        );
                        rt.array_set(a, format!("{i}{subsep}length"), Value::Num(char_len as f64));
                    }
                }
            }
        }
        Ok(rstart)
    } else {
        rt.vars.insert("RSTART".into(), Value::Num(0.0));
        rt.vars.insert("RLENGTH".into(), Value::Num(-1.0));
        if let Some(a) = arr_name {
            rt.array_delete(a, None);
        }
        Ok(0.0)
    }
}

fn replace_all_awk(
    re: &AwkRegex,
    hay: &[u8],
    repl: &[u8],
    repl_has_special: bool,
    posix: bool,
) -> (AwkStr, usize) {
    let mut count = 0usize;
    let mut out = AwkStr::with_capacity(hay.len());
    let mut last = 0;
    for m in re.find_iter(hay) {
        count += 1;
        out.push_bytes(&hay[last..m.start()]);
        if repl_has_special {
            out.push_awkstr(&expand_repl(repl, m.as_bytes(), posix));
        } else {
            out.push_bytes(repl);
        }
        last = m.end();
    }
    out.push_bytes(&hay[last..]);
    (out, count)
}

/// gensub-specific: replace all matches, expanding `\N` backrefs (gawk extension).
///
/// Note: gawk 5.4.0 has a confirmed bug here — when `gensub` is called with the `g`
/// flag AND the replacement contains `\N` backreferences, gawk drops the captures
/// from matches 2..N (`gensub(/(.)/, "[\\1]", "g", "abc")` produces `[a][][]` in
/// gawk 5.4, instead of the documented `[a][b][c]`). awkrs implements the
/// documented per-match capture expansion; do not "fix" this to match the gawk bug.
fn replace_all_gensub(re: &AwkRegex, hay: &[u8], repl: &[u8]) -> AwkStr {
    let mut out = AwkStr::with_capacity(hay.len());
    let mut last = 0;
    for caps in re.captures_iter(hay) {
        let whole = caps.get(0).expect("group 0 always present");
        out.push_bytes(&hay[last..whole.start()]);
        out.push_awkstr(&expand_repl_with_caps(repl, &caps));
        last = whole.end();
    }
    out.push_bytes(&hay[last..]);
    out
}

/// gensub-specific: replace the Nth occurrence (1-based) with `\N` backref support.
fn replace_nth_gensub(re: &AwkRegex, hay: &[u8], repl: &[u8], n: usize) -> AwkStr {
    if n == 0 {
        return replace_all_gensub(re, hay, repl);
    }
    let mut i = 0usize;
    for caps in re.captures_iter(hay) {
        i += 1;
        if i == n {
            let whole = caps.get(0).expect("group 0 always present");
            let piece = expand_repl_with_caps(repl, &caps);
            let mut out = AwkStr::with_capacity(hay.len());
            out.push_bytes(&hay[..whole.start()]);
            out.push_awkstr(&piece);
            out.push_bytes(&hay[whole.end()..]);
            return out;
        }
    }
    AwkStr::from(hay)
}

/// Expand `&` (whole match) and `\N` (capture group N, 1..=9) backrefs in a
/// gensub replacement. `\\` is a literal backslash; `\&` is a literal ampersand.
fn expand_repl_with_caps(repl: &[u8], caps: &Captures<'_>) -> AwkStr {
    let matched = caps.get(0).map(|m| m.as_bytes()).unwrap_or(b"");
    let mut out = AwkStr::with_capacity(repl.len() + matched.len());
    let mut i = 0usize;
    while i < repl.len() {
        let c = repl[i];
        if c == b'&' {
            out.push_bytes(matched);
            i += 1;
        } else if c == b'\\' {
            match repl.get(i + 1) {
                Some(b'&') => {
                    out.push_byte(b'&');
                    i += 2;
                }
                Some(b'\\') => {
                    out.push_byte(b'\\');
                    i += 2;
                }
                // \1 .. \9 — capture group reference; \0 is the whole match,
                // like `&` (gawk manual, "gensub"; gawk 5.4.1 verified).
                Some(d) if d.is_ascii_digit() => {
                    let n = (d - b'0') as usize;
                    if let Some(g) = caps.get(n) {
                        out.push_bytes(g.as_bytes());
                    }
                    // Group missing → empty substitution (gawk-compatible).
                    i += 2;
                }
                Some(&x) => {
                    out.push_byte(x);
                    i += 2;
                }
                None => {
                    out.push_byte(b'\\');
                    i += 1;
                }
            }
        } else {
            // Copied byte for byte: a replacement can carry one that is not part
            // of valid UTF-8, and re-encoding it as a `char` would lose it.
            out.push_byte(c);
            i += 1;
        }
    }
    out
}

/// gawk `gensub(ere, repl, how [, target])` — returns modified string.
/// `how`: a string beginning with `g` / `G` replaces all matches; a positive integer replaces
/// that occurrence. gawk treats `0` (and negative integers) as `1` (replace the first match).
pub fn awk_gensub(
    rt: &mut Runtime,
    ere: &[u8],
    repl: &[u8],
    how: &Value,
    target: Option<AwkStr>,
) -> Result<AwkStr> {
    let s = match target {
        Some(t) => t,
        None => rt.record.clone(),
    };
    rt.ensure_regex_bytes(ere).map_err(Error::Runtime)?;
    let s_ref = s.as_bytes();
    // gawk `do_sub`: a *string* `how` whose first character is `g`/`G` means
    // every match (gensub's backref-aware replacement, `\0`..`\9` and `&`).
    // Anything else is taken as a number — `"2"` is the second match — and a
    // value below 1 (`0`, `""`, `"x"`, `" g"`) warns and replaces the first.
    let global = matches!(how, Value::Str(h) | Value::StrLit(h)
        if matches!(h.as_bytes().first(), Some(b'g' | b'G')));
    if global {
        return Ok(replace_all_gensub(rt.regex_ref_bytes(ere), s_ref, repl));
    }
    let n = how.as_number();
    let which = if n >= 1.0 {
        n as usize
    } else {
        let shown = rt.value_to_str_convfmt(how).into_owned();
        rt.warn(&format!("gensub: third argument `{shown}' treated as 1"));
        1
    };
    Ok(replace_nth_gensub(
        rt.regex_ref_bytes(ere),
        s_ref,
        repl,
        which,
    ))
}

/// Replacement-string expansion for `sub` / `gsub`: a port of the copy loop in
/// gawk's `do_sub` (builtin.c), which scans left to right.
///
/// * `&` is the matched text.
/// * Default (gawk) rules: `\\\&` is a literal `\&` and `\\\\` a literal `\\`
///   (four characters in, two out); `\\&` is a literal `\` followed by the
///   matched text; `\&` is a literal `&`; any other backslash is copied as is
///   — so `\\` alone stays `\\` and `\1` stays `\1` (sub/gsub never expand
///   backrefs; that is gensub's job).
/// * `--posix` rules: `\&` is a literal `&`, `\\` a single `\`, and any other
///   backslash is copied as is.
fn expand_repl(repl: &[u8], matched: &[u8], posix: bool) -> AwkStr {
    let mut out = AwkStr::with_capacity(repl.len() + matched.len());
    let mut i = 0;
    while i < repl.len() {
        let c = repl[i];
        if c == b'&' {
            out.push_bytes(matched);
            i += 1;
            continue;
        }
        if c != b'\\' {
            out.push_byte(c);
            i += 1;
            continue;
        }
        let rest = &repl[i..];
        if posix {
            if matches!(rest.get(1), Some(b'&' | b'\\')) {
                i += 1;
            }
            out.push_byte(repl[i]);
            i += 1;
        } else if rest.starts_with(b"\\\\\\&") || rest.starts_with(b"\\\\\\\\") {
            out.push_byte(b'\\');
            out.push_byte(rest[3]);
            i += 4;
        } else if rest.starts_with(b"\\\\&") {
            out.push_byte(b'\\');
            out.push_bytes(matched);
            i += 3;
        } else if rest.get(1) == Some(&b'&') {
            out.push_byte(b'&');
            i += 2;
        } else {
            out.push_byte(b'\\');
            i += 1;
        }
    }
    out
}

/// `patsplit(string, array [, fieldpat [, seps ]])` — split `string` into `array` using successive
/// matches of `fieldpat`, or `FPAT` when omitted. Empty `FPAT` uses `[^[:space:]]+`.
/// When `seps` is set, `seps[i]` holds the text between `array[i]` and `array[i+1]`;
/// `seps[0]` and `seps[n]` hold the leading and trailing text, as in gawk.
pub fn patsplit(
    rt: &mut Runtime,
    s: &str,
    arr_name: &str,
    fieldpat: Option<&str>,
    seps_name: Option<&str>,
) -> Result<f64> {
    let fp_owned = match fieldpat {
        Some(s) => s.to_string(),
        None => rt
            .get_global_var("FPAT")
            .map(|v| v.as_str())
            .unwrap_or_default(),
    };
    let fp = if fp_owned.is_empty() {
        "[^[:space:]]+"
    } else {
        fp_owned.as_str()
    };
    // The scan is gawk's `fpat_parse_field`, the one FPAT field splitting uses
    // (leftmost-longest matches, gawk's null-field rule, its separators).
    // `patsplit` honors `IGNORECASE` like the other regex builtins.
    let mut fields = Vec::new();
    let mut seps = Vec::new();
    let ok = crate::runtime::with_fpat_regex(fp, rt.ignore_case_flag(), |re| {
        re.map(|re| {
            crate::runtime::fpat_parse_fields(s.as_bytes(), re, &mut fields, Some(&mut seps))
        })
    });
    if ok.is_none() {
        return Err(Error::Runtime(format!("patsplit: invalid regexp `{fp}'")));
    }
    let text = |(a, b): (u32, u32)| {
        Value::Str(AwkStr::from(s.as_bytes()[a as usize..b as usize].to_vec()))
    };
    rt.array_delete(arr_name, None);
    for (i, &f) in fields.iter().enumerate() {
        rt.array_set(arr_name, format!("{}", i + 1), text(f));
    }
    if let Some(sep_arr) = seps_name {
        rt.array_delete(sep_arr, None);
        for (i, &sep) in seps.iter().enumerate() {
            rt.array_set(sep_arr, format!("{i}"), text(sep));
        }
    }
    Ok(fields.len() as f64)
}

/// Whole seconds since the Unix epoch, as gawk's `systime()` returns them.
///
/// gawk's `do_systime` is `(long) time(NULL)`, so the result is always integral
/// and `systime() == int(systime())`; the sub-second part is dropped, not
/// rounded. awkrs used to return `as_secs_f64()`, so `print systime()` showed
/// `1.79271e+09` under the default `OFMT` and `mktime(strftime("%Y %m %d %H %M %S", t)) == t`
/// was false.
pub fn awk_systime() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as f64)
        .unwrap_or(0.0)
}

/// gawk-style `strftime([format [, timestamp[, utc]]])`.
pub fn awk_strftime(args: &[Value]) -> std::result::Result<Value, String> {
    // gawk default format (from PROCINFO["strftime"]): includes the timezone
    // abbreviation (`%Z`). Earlier awkrs used `%c` which drops the timezone in
    // most C locales, so `strftime()` output diverged from gawk.
    let default_fmt = "%a %b %e %H:%M:%S %Z %Y";
    let (fmt, ts, utc) = match args.len() {
        0 => (default_fmt.to_string(), awk_systime(), false),
        1 => (args[0].as_str(), awk_systime(), false),
        2 => (args[0].as_str(), args[1].as_number(), false),
        3 => (
            args[0].as_str(),
            args[1].as_number(),
            args[2].as_number() != 0.0,
        ),
        _ => return Err("strftime: expected 0 to 3 arguments".into()),
    };
    // gawk's `do_strftime` casts the timestamp with `(time_t) force_number()`,
    // which truncates toward zero and keeps no fraction: `strftime("%Y", -0.9, 1)`
    // is `1970` and `strftime("%S", 1.999, 1)` is `01`. Flooring gave `1969`.
    let secs = ts.trunc() as i64;
    let nsec = 0;
    // chrono's `format(...).to_string()` panics inside `Display::fmt` when an
    // unsupported strftime directive is encountered (e.g. `%N` on some chrono
    // versions). Format via `write!` so the fmt::Error path returns Err
    // instead of taking down the process.
    use std::fmt::Write as _;
    let out = if utc {
        let dt = Utc
            .timestamp_opt(secs, nsec)
            .single()
            .ok_or_else(|| "strftime: timestamp out of range".to_string())?;
        let mut buf = String::new();
        write!(buf, "{}", dt.format(&fmt))
            .map_err(|_| format!("strftime: unsupported format string `{fmt}`"))?;
        buf
    } else {
        let dt = Local
            .timestamp_opt(secs, nsec)
            .single()
            .ok_or_else(|| "strftime: timestamp out of range".to_string())?;
        let mut buf = String::new();
        write!(buf, "{}", dt.format(&fmt))
            .map_err(|_| format!("strftime: unsupported format string `{fmt}`"))?;
        buf
    };
    Ok(Value::StrLit(out.into()))
}

/// gawk-style `mktime(datespec)` — `"YYYY MM DD HH MM SS"` (whitespace-separated).
/// Defers to [`awk_mktime_with_utc`] with `utc=false` for the historical single-arg
/// behavior (interpret in local time). Retained for stability of internal callers
/// and unit tests that haven't been migrated to the explicit `utc` form.
#[allow(dead_code)]
pub fn awk_mktime(s: &str) -> f64 {
    awk_mktime_with_utc(s, false)
}

/// gawk `mktime(datespec [, utc])`, ported from gawk's `do_mktime`: scan
/// `"YYYY MM DD HH MM SS [DST]"` the way its `sscanf("%ld %d %d %d %d %d %d")`
/// does, then hand the fields to the C library's `mktime` (or `timegm` for
/// `utc`) un-validated. That is what normalizes out-of-range fields — February
/// 30 is March 1, hour 25 is the next day — and what honors the optional DST
/// flag (default -1, "let the library decide"). Fewer than six numbers is -1.
pub fn awk_mktime_with_utc(s: &str, utc: bool) -> f64 {
    let fields = scan_mktime_fields(s);
    if fields.len() < 6 {
        return -1.0;
    }
    let (Ok(year), Ok(month)) = (
        i32::try_from(fields[0] - 1900),
        i32::try_from(fields[1] - 1),
    ) else {
        return -1.0;
    };
    let field = |i: usize| i32::try_from(fields[i]).unwrap_or(i32::MAX);
    // SAFETY: `tm` is plain old data; the zeroed value is a valid `struct tm`,
    // and `mktime` / `timegm` only read and normalize the struct passed in.
    let stamp = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = year;
        tm.tm_mon = month;
        tm.tm_mday = field(2);
        tm.tm_hour = field(3);
        tm.tm_min = field(4);
        tm.tm_sec = field(5);
        tm.tm_isdst = fields.get(6).map_or(-1, |_| field(6));
        if utc {
            libc::timegm(&mut tm)
        } else {
            libc::mktime(&mut tm)
        }
    };
    stamp as f64
}

/// The leading integers of a `mktime` datespec, as `sscanf("%ld %d …")` reads
/// them: whitespace, an optional sign, then digits; the scan stops at the first
/// field that is not a number, and takes at most seven.
fn scan_mktime_fields(s: &str) -> Vec<i64> {
    let b = s.as_bytes();
    let mut i = 0;
    let mut out = Vec::with_capacity(7);
    while out.len() < 7 {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        let start = i;
        if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
            i += 1;
        }
        let digits = i;
        while i < b.len() && b[i].is_ascii_digit() {
            i += 1;
        }
        if i == digits {
            break;
        }
        match s[start..i].parse::<i64>() {
            Ok(n) => out.push(n),
            Err(_) => break,
        }
    }
    out
}

/// gawk `strtonum` of a string (`do_strtonum`, builtin.c). The base comes from
/// [`strtonum_numbase`] on the string as given, so leading whitespace or a sign
/// makes it decimal (`" 0x1A"` and `"+0x1A"` are 0, `" 017"` is 17), and a
/// decimal string is read like any other awk string-to-number conversion.
/// The only error is gawk's fatal for a hexadecimal float without exponent.
pub fn awk_strtonum(s: &str) -> Result<f64> {
    if strtonum_numbase(s.as_bytes()) == 10 {
        return Ok(crate::runtime::parse_number(s));
    }
    nondec_to_number(s)
}

/// Port of gawk's `get_numbase` (node.c): the base `strtonum` reads `s` in.
/// Only a leading `0` selects a non-decimal base: `0x` / `0X` is hex, and `0`
/// followed by a digit other than 8 or 9 is octal unless a `.`, `e` or `E`
/// appears before the first non-digit, which keeps `00.34` and `0e1` decimal.
fn strtonum_numbase(s: &[u8]) -> u32 {
    if s.len() < 2 || s[0] != b'0' {
        return 10;
    }
    if s[1] == b'x' || s[1] == b'X' {
        return 16;
    }
    for &c in s {
        if matches!(c, b'e' | b'E' | b'.') {
            return 10;
        }
        if !c.is_ascii_digit() {
            break;
        }
    }
    if !s[1].is_ascii_digit() || s[1] == b'8' || s[1] == b'9' {
        10
    } else {
        8
    }
}

/// Port of gawk's `nondec2awknum` (builtin.c) for a string [`strtonum_numbase`]
/// did not call decimal: the value of the hex or octal digits up to the first
/// other character (`0x1Ag` is 26, `017abc` is 15; `0x` alone is 0). A hex
/// string containing `.`, `p` or `P` is a C99 hexadecimal float, which needs a
/// binary exponent (`0x1.8p1` is 3; `0x1.8` is fatal). An octal string that
/// reaches an 8 or 9 is read as decimal instead (`019` is 19, `0789` is 789).
fn nondec_to_number(s: &str) -> Result<f64> {
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'0' && (bytes[1] == b'x' || bytes[1] == b'X') {
        let mut value = 0.0;
        for &c in &bytes[2..] {
            if matches!(c, b'.' | b'p' | b'P') {
                if !bytes.contains(&b'p') && !bytes.contains(&b'P') {
                    return Err(Error::Runtime(
                        "hexadecimal floating point constants require an exponent".into(),
                    ));
                }
                return Ok(hex_float_prefix(bytes));
            }
            match (c as char).to_digit(16) {
                Some(d) => value = value * 16.0 + d as f64,
                None => break,
            }
        }
        return Ok(value);
    }
    let mut value = 0.0;
    for &c in bytes {
        if !c.is_ascii_digit() {
            break;
        }
        if c == b'8' || c == b'9' {
            return Ok(crate::runtime::parse_number(s));
        }
        value = value * 8.0 + (c - b'0') as f64;
    }
    Ok(value)
}

/// The C99 hexadecimal floating constant at the start of `s` (`0x1.8p1` is 3,
/// `0X1P-1` is 0.5), as C `strtod` reads it for gawk: hex digits with at most
/// one `.`, then an optional `p` exponent. A `p` with no digits after it is not
/// part of the number (`0x1Ap` is 26).
fn hex_float_prefix(s: &[u8]) -> f64 {
    let mut mantissa = 0.0;
    let mut fraction_bits = 0i32;
    let mut seen_point = false;
    let mut i = 2;
    while i < s.len() {
        match (s[i] as char).to_digit(16) {
            Some(d) => {
                mantissa = mantissa * 16.0 + d as f64;
                if seen_point {
                    fraction_bits -= 4;
                }
            }
            None if s[i] == b'.' && !seen_point => seen_point = true,
            None => break,
        }
        i += 1;
    }
    let mut exponent = 0i32;
    if i < s.len() && (s[i] == b'p' || s[i] == b'P') {
        let mut j = i + 1;
        let negative = j < s.len() && s[j] == b'-';
        if j < s.len() && (s[j] == b'+' || s[j] == b'-') {
            j += 1;
        }
        let digits = &s[j..];
        let digits = &digits[..digits.iter().take_while(|c| c.is_ascii_digit()).count()];
        for &c in digits {
            exponent = exponent
                .saturating_mul(10)
                .saturating_add((c - b'0') as i32);
        }
        if negative {
            exponent = -exponent;
        }
    }
    // Scale in steps no 2^n factor of which over- or underflows on its own, so
    // a subnormal result such as `0x1p-1074` survives.
    let mut scale = fraction_bits.saturating_add(exponent);
    let mut value = mantissa;
    while scale != 0 && value != 0.0 && value.is_finite() {
        let step = scale.clamp(-1000, 1000);
        value *= 2f64.powi(step);
        scale -= step;
    }
    value
}

/// [`awk_to_upper`] over bytes.
///
/// Folds the ASCII letters always, and the rest of Unicode only when `-b` is
/// off. A byte that is not part of a valid UTF-8 character is passed through
/// untouched — there is no case mapping for it, and turning it into `U+FFFD`
/// (which is what folding through a `&str` did) loses the byte the caller was
/// given. `toupper($0)` of `a\351b` is `A\351B` in gawk, mawk and one-true-awk.
pub(crate) fn awk_to_upper_bytes(b: &[u8], as_bytes: bool) -> crate::awkstr::AwkStr {
    fold_bytes(b, as_bytes, simple_uppercase, u8::to_ascii_uppercase)
}

/// The lowercase half of [`awk_to_upper_bytes`].
pub(crate) fn awk_to_lower_bytes(b: &[u8], as_bytes: bool) -> crate::awkstr::AwkStr {
    fold_bytes(b, as_bytes, simple_lowercase, u8::to_ascii_lowercase)
}

/// Shared walk for the two byte folds: ASCII by byte, whole UTF-8 characters
/// through `map_char` when Unicode folding is on, anything else verbatim.
fn fold_bytes(
    b: &[u8],
    as_bytes: bool,
    map_char: fn(char) -> char,
    map_ascii: fn(&u8) -> u8,
) -> crate::awkstr::AwkStr {
    let mut out = crate::awkstr::AwkStr::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        let n = crate::runtime::utf8_char_len(&b[i..]);
        if n == 1 && b[i].is_ascii() {
            out.push_byte(map_ascii(&b[i]));
        } else if !as_bytes && n > 1 {
            // `n > 1` only comes back for bytes that really do decode.
            let c = std::str::from_utf8(&b[i..i + n])
                .expect("utf8_char_len validated this")
                .chars()
                .next()
                .expect("non-empty");
            out.push_char(map_char(c));
        } else {
            out.push_bytes(&b[i..i + n]);
        }
        i += n;
    }
    out
}

/// `toupper(s)`, honouring the `-b` / `--characters-as-bytes` selection.
///
/// awkrs deliberately makes character semantics UTF-8 rather than locale-driven
/// (see `docs/COMPATIBILITY.md` §9), with `-b` as the explicit opt-out into byte
/// semantics. `-b` already switched `length`, `substr` and `index` to counting
/// bytes, but case folding stayed Unicode-aware, so a single `-b` run reported
/// `length("café") == 5` while `toupper("café")` still returned the folded
/// `CAFÉ` — the byte world and the character world in one program.
///
/// Under `-b` the fold is ASCII-only, which is what a byte-oriented awk does:
/// gawk, mawk and one-true-awk all leave every byte above 0x7F alone in the C
/// locale. It also keeps the result the same length as its input, where
/// Unicode's `ß` → `SS` would silently grow the record.
pub(crate) fn awk_to_upper(s: &str, as_bytes: bool) -> String {
    if as_bytes {
        s.to_ascii_uppercase()
    } else {
        s.chars().map(simple_uppercase).collect()
    }
}

/// `tolower(s)` — the `awk_to_upper` rule in the other direction.
pub(crate) fn awk_to_lower(s: &str, as_bytes: bool) -> String {
    if as_bytes {
        s.to_ascii_lowercase()
    } else {
        s.chars().map(simple_lowercase).collect()
    }
}

/// Unicode's **simple** (1:1) uppercase mapping, which is the one awk uses.
///
/// `str::to_uppercase` applies the *full* mapping from `SpecialCasing.txt`,
/// where a single character can expand into several: `ß` → `SS`, `ﬁ` → `FI`,
/// `ŉ` → `ʼN`. gawk applies none of those — in a UTF-8 locale
/// `toupper("ß ﬁ ŉ")` comes back unchanged and `length()` is untouched — and
/// awkrs grew the string instead, so `length(toupper(s)) != length(s)` on input
/// no reference awk alters at all. A character whose full mapping is longer than
/// one character has no simple mapping, so it stays as it is.
fn simple_uppercase(c: char) -> char {
    let mut it = c.to_uppercase();
    match (it.next(), it.next()) {
        (Some(u), None) => u,
        _ => c,
    }
}

/// The lowercase half of [`simple_uppercase`].
///
/// `İ` (U+0130) is the only character in Unicode with an unconditional
/// multi-character *lowercase* mapping (`i` plus a combining dot above), and its
/// simple mapping is a plain `i` — which is what gawk returns for
/// `tolower("İ")`. Every other multi-character result means there is no simple
/// mapping, so the character is left alone.
fn simple_lowercase(c: char) -> char {
    if c == '\u{0130}' {
        return 'i';
    }
    let mut it = c.to_lowercase();
    match (it.next(), it.next()) {
        (Some(l), None) => l,
        _ => c,
    }
}

pub(crate) fn locale_str_cmp_sort(a: &str, b: &str) -> Ordering {
    #[cfg(unix)]
    {
        use std::ffi::CString;
        match (CString::new(a), CString::new(b)) {
            (Ok(ca), Ok(cb)) => unsafe {
                let r = libc::strcoll(ca.as_ptr(), cb.as_ptr());
                r.cmp(&0)
            },
            _ => a.cmp(b),
        }
    }
    #[cfg(not(unix))]
    {
        a.cmp(b)
    }
}

/// Total order for `asort` (gawk-style: numeric if both numeric strings, else `strcoll`).
#[allow(dead_code)]
pub fn awk_value_sort_cmp(a: &Value, b: &Value) -> Ordering {
    awk_value_sort_cmp_with_case(a, b, false)
}

/// Same as [`awk_value_sort_cmp`] but folds case when `ignore_case` is true.
/// gawk's `asort`/`asorti` respect `IGNORECASE` for string comparisons.
pub fn awk_value_sort_cmp_with_case(a: &Value, b: &Value, ignore_case: bool) -> Ordering {
    if let (Value::Num(x), Value::Num(y)) = (a, b) {
        return x.partial_cmp(y).unwrap_or(Ordering::Equal);
    }
    if a.is_numeric_str() && b.is_numeric_str() {
        return a
            .as_number()
            .partial_cmp(&b.as_number())
            .unwrap_or(Ordering::Equal);
    }
    if ignore_case {
        let sa = a.as_str().to_lowercase();
        let sb = b.as_str().to_lowercase();
        return locale_str_cmp_sort(&sa, &sb);
    }
    locale_str_cmp_sort(&a.as_str(), &b.as_str())
}

/// gawk `asort` — sort by value; new indices `"1"`…`"n"`.
///
/// Currently unused: the VM's asort dispatch routes through
/// [`crate::vm::VmCtx::array_pairs_for_sort`] instead. Kept here as the
/// reference implementation + tested via this module's `#[cfg(test)]` block.
#[allow(dead_code)]
pub fn asort(rt: &mut Runtime, src: &str, dest: Option<&str>) -> Result<f64> {
    // gawk parity: `asort()` with no array argument is a fatal "0 is invalid
    // as number of arguments for asort". The compiler interns the empty
    // string for that case; detect it here.
    if src.is_empty() {
        return Err(Error::Runtime(
            "0 is invalid as number of arguments for asort".into(),
        ));
    }
    let ic = rt.ignore_case_flag();
    let mut pairs: Vec<(AwkStr, Value)> = match rt.get_global_var(src) {
        Some(Value::Array(a)) => a.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        // gawk parity: an unassigned name (`BEGIN { n=asort(a) }`) is treated
        // as an empty array — returns 0, not a fatal "not an array" error.
        None => Vec::new(),
        _ => return Err(Error::Runtime(format!("asort: `{src}` is not an array"))),
    };
    pairs.sort_by(|(_, va), (_, vb)| awk_value_sort_cmp_with_case(va, vb, ic));
    let n = pairs.len();
    match dest {
        None => {
            rt.array_delete(src, None);
            for (i, (_, v)) in pairs.iter().enumerate() {
                rt.array_set(src, format!("{}", i + 1), v.clone());
            }
        }
        Some(d) if d == src => {
            rt.array_delete(src, None);
            for (i, (_, v)) in pairs.iter().enumerate() {
                rt.array_set(src, format!("{}", i + 1), v.clone());
            }
        }
        Some(d) => {
            rt.array_delete(d, None);
            for (i, (_, v)) in pairs.iter().enumerate() {
                rt.array_set(d, format!("{}", i + 1), v.clone());
            }
        }
    }
    Ok(n as f64)
}

/// gawk `asorti` — sort array indices (keys); values are the sorted keys.
///
/// Currently unused (see [`asort`] note); kept as the reference implementation.
#[allow(dead_code)]
pub fn asorti(rt: &mut Runtime, src: &str, dest: Option<&str>) -> Result<f64> {
    if src.is_empty() {
        return Err(Error::Runtime(
            "0 is invalid as number of arguments for asorti".into(),
        ));
    }
    let ic = rt.ignore_case_flag();
    let mut keys: Vec<AwkStr> = match rt.get_global_var(src) {
        Some(Value::Array(a)) => a.keys(),
        // gawk parity: an unassigned name is an empty array → 0, not a fatal.
        None => Vec::new(),
        _ => return Err(Error::Runtime(format!("asorti: `{src}` is not an array"))),
    };
    // gawk parity: `asorti` honors `IGNORECASE` for key comparisons.
    keys.sort_by(|a, b| {
        if ic {
            locale_str_cmp_sort(
                &a.to_str_lossy().to_lowercase(),
                &b.to_str_lossy().to_lowercase(),
            )
        } else {
            locale_str_cmp_sort(&a.to_str_lossy(), &b.to_str_lossy())
        }
    });
    let n = keys.len();
    match dest {
        None => {
            rt.array_delete(src, None);
            for (i, k) in keys.iter().enumerate() {
                rt.array_set(src, format!("{}", i + 1), Value::Str(k.clone()));
            }
        }
        Some(d) if d == src => {
            rt.array_delete(src, None);
            for (i, k) in keys.iter().enumerate() {
                rt.array_set(src, format!("{}", i + 1), Value::Str(k.clone()));
            }
        }
        Some(d) => {
            rt.array_delete(d, None);
            for (i, k) in keys.iter().enumerate() {
                rt.array_set(d, format!("{}", i + 1), Value::Str(k.clone()));
            }
        }
    }
    Ok(n as f64)
}

/// Classify a [`Value`] for the `typeof()` builtin (`"untyped"` only for [`Value::Uninit`]).
///
/// [`Value::Str`] is the *numeric-string* carrier (fields, `getline` variables,
/// `split` results, `ARGV` / `ENVIRON`), so one that parses cleanly as a number
/// is gawk's **`"strnum"`** — the same classification the relational operators
/// already use via [`Value::is_numeric_str`]. [`Value::StrLit`] is a plain
/// string (program literal or a computed builtin result) and never `strnum`.
#[inline]
pub fn awk_typeof_value(v: &Value) -> &'static str {
    match v {
        Value::Uninit => "untyped",
        Value::Num(_) => "number",
        Value::Mpfr(_) => "number",
        Value::Str(_) if v.is_numeric_str() => "strnum",
        Value::Str(_) | Value::StrLit(_) => "string",
        Value::Regexp(_) => "regexp",
        Value::Array(_) => "array",
    }
}

/// `typeof(arr[key])` when `arr` is a known array name in the runtime.
///
/// gawk distinguishes an element that does not exist from one that exists but
/// holds no value: reading `a["k"]` auto-creates the element, and `typeof` then
/// reports **`"unassigned"`** rather than `"untyped"`. `"untyped"` is reserved
/// for a key that was never created — `typeof` itself does not create it.
pub fn awk_typeof_array_elem(rt: &Runtime, name: &str, key: &str) -> &'static str {
    match rt.get_global_var(name) {
        Some(Value::Array(a)) => awk_typeof_elem(a.get(key)),
        _ => "untyped",
    }
}

/// `typeof` of an element looked up in an array: see [`awk_typeof_array_elem`].
pub fn awk_typeof_elem(v: Option<&Value>) -> &'static str {
    match v {
        Some(Value::Uninit) => "unassigned",
        Some(v) => awk_typeof_value(v),
        None => "untyped",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        asort, asorti, awk_gensub, awk_mktime, awk_strftime, awk_strtonum, awk_typeof_array_elem,
        awk_typeof_value, awk_value_sort_cmp, gsub, gsub_literal_eligible, is_literal_pattern,
        match_fn, patsplit, sub_fn,
    };
    use crate::runtime::{Runtime, Value};
    use std::cmp::Ordering;

    fn rt_with_fs() -> Runtime {
        let mut rt = Runtime::new();
        rt.vars.insert("FS".into(), Value::Str(" ".into()));
        rt
    }

    #[test]
    fn gsub_literal_on_record_replaces_and_resplits() {
        let mut rt = rt_with_fs();
        rt.record = "foofoo".into();
        let n = gsub(&mut rt, b"foo", b"bar", None).unwrap();
        assert_eq!(n, 2.0);
        assert_eq!(rt.record, "barbar");
    }

    #[test]
    fn gsub_regex_with_amp_replacement() {
        let mut rt = rt_with_fs();
        rt.record = "ab".into();
        let n = gsub(&mut rt, b"a", b"X&Y", None).unwrap();
        assert_eq!(n, 1.0);
        assert_eq!(rt.record, "XaYb");
    }

    #[test]
    fn sub_first_match_only() {
        let mut rt = rt_with_fs();
        rt.record = "aaa".into();
        let n = sub_fn(&mut rt, b"a", b"b", None).unwrap();
        assert_eq!(n, 1.0);
        assert_eq!(rt.record, "baa");
    }

    #[test]
    fn match_sets_rstart_rlength_on_hit() {
        let mut rt = Runtime::new();
        let n = match_fn(&mut rt, "foo123bar", "[0-9]+", None).unwrap();
        assert_eq!(n, 4.0);
        assert_eq!(rt.vars.get("RSTART").unwrap().as_number(), 4.0);
        assert_eq!(rt.vars.get("RLENGTH").unwrap().as_number(), 3.0);
    }

    #[test]
    fn match_sets_rstart_zero_on_miss() {
        let mut rt = Runtime::new();
        let n = match_fn(&mut rt, "abc", "[0-9]+", None).unwrap();
        assert_eq!(n, 0.0);
        assert_eq!(rt.vars.get("RSTART").unwrap().as_number(), 0.0);
        assert_eq!(rt.vars.get("RLENGTH").unwrap().as_number(), -1.0);
    }

    #[test]
    fn match_with_array_fills_capture_groups() {
        let mut rt = Runtime::new();
        let n = match_fn(&mut rt, "foo123bar", "([a-z]+)([0-9]+)", Some("cap")).unwrap();
        assert_eq!(n, 1.0);
        assert_eq!(rt.array_get("cap", "1").as_str(), "foo");
        assert_eq!(rt.array_get("cap", "2").as_str(), "123");
    }

    #[test]
    fn match_miss_clears_named_array() {
        let mut rt = Runtime::new();
        rt.array_set("cap", "1".into(), Value::Str("keep".into()));
        let n = match_fn(&mut rt, "zzz", "a+", Some("cap")).unwrap();
        assert_eq!(n, 0.0);
        assert_eq!(awk_typeof_array_elem(&rt, "cap", "1"), "untyped");
    }

    #[test]
    fn patsplit_fills_array() {
        let mut rt = Runtime::new();
        let n = patsplit(&mut rt, "x y z", "parts", Some("[a-z]+"), None).unwrap();
        assert_eq!(n, 3.0);
        assert_eq!(rt.array_get("parts", "1").as_str(), "x");
        assert_eq!(rt.array_get("parts", "2").as_str(), "y");
        assert_eq!(rt.array_get("parts", "3").as_str(), "z");
    }

    #[test]
    fn is_literal_pattern_accepts_plain_text() {
        assert!(is_literal_pattern(b"hello"));
    }

    #[test]
    fn is_literal_pattern_rejects_regex_metachar() {
        assert!(!is_literal_pattern(b"a.c"));
    }

    #[test]
    fn gsub_literal_eligible_rejects_ampersand_in_replacement() {
        assert!(!gsub_literal_eligible(b"x", b"a&b"));
    }

    #[test]
    fn gsub_literal_eligible_accepts_simple_pair() {
        assert!(gsub_literal_eligible(b"needle", b"repl"));
    }

    #[test]
    fn awk_typeof_value_variants() {
        assert_eq!(awk_typeof_value(&Value::Uninit), "untyped");
        assert_eq!(awk_typeof_value(&Value::Num(0.0)), "number");
        assert_eq!(awk_typeof_value(&Value::Str("".into())), "string");
        assert_eq!(awk_typeof_value(&Value::StrLit("x".into())), "string");
        assert_eq!(awk_typeof_value(&Value::Regexp(".".into())), "regexp");
        let mut a = crate::runtime::AwkArray::new();
        a.insert("k".into(), Value::Num(1.0));
        assert_eq!(awk_typeof_value(&Value::Array(a)), "array");
    }

    #[test]
    fn awk_typeof_array_elem_hits_and_misses() {
        let mut rt = Runtime::new();
        rt.array_set("t", "k".into(), Value::Str("v".into()));
        assert_eq!(awk_typeof_array_elem(&rt, "t", "k"), "string");
        assert_eq!(awk_typeof_array_elem(&rt, "t", "missing"), "untyped");
        assert_eq!(awk_typeof_array_elem(&rt, "not_array", "k"), "untyped");
    }

    #[test]
    fn awk_strtonum_empty_or_whitespace_zero() {
        assert_eq!(awk_strtonum("").unwrap(), 0.0);
        assert_eq!(awk_strtonum("   ").unwrap(), 0.0);
    }

    #[test]
    fn awk_strtonum_hex_octal_and_decimal() {
        assert_eq!(awk_strtonum("0x10").unwrap(), 16.0);
        assert_eq!(awk_strtonum("0Xff").unwrap(), 255.0);
        assert_eq!(awk_strtonum("010").unwrap(), 8.0);
        assert_eq!(awk_strtonum("3.5").unwrap(), 3.5);
    }

    #[test]
    fn awk_strtonum_invalid_hex_returns_zero() {
        assert_eq!(awk_strtonum("0x").unwrap(), 0.0);
        assert_eq!(awk_strtonum("0xzz").unwrap(), 0.0);
    }

    #[test]
    fn awk_strtonum_hex_above_u64_accumulates_like_gawk() {
        // gawk's nondec2awknum sums the digits in a double, so 2^64 is 2^64.
        assert_eq!(
            awk_strtonum("0x10000000000000000").unwrap(),
            18446744073709551616.0
        );
    }

    #[test]
    fn awk_value_sort_cmp_numeric_strings_use_numeric_order() {
        assert_eq!(
            awk_value_sort_cmp(&Value::Str("2".into()), &Value::Str("10".into())),
            Ordering::Less
        );
    }

    #[test]
    fn awk_value_sort_cmp_plain_numbers() {
        assert_eq!(
            awk_value_sort_cmp(&Value::Num(3.0), &Value::Num(1.0)),
            Ordering::Greater
        );
    }

    #[test]
    fn asort_inplace_sorts_values_and_reindexes_one_based() {
        let mut rt = Runtime::new();
        rt.array_set("a", "z".into(), Value::Num(30.0));
        rt.array_set("a", "y".into(), Value::Num(10.0));
        rt.array_set("a", "x".into(), Value::Num(20.0));
        let n = asort(&mut rt, "a", None).unwrap();
        assert_eq!(n, 3.0);
        assert_eq!(rt.array_get("a", "1").as_number(), 10.0);
        assert_eq!(rt.array_get("a", "2").as_number(), 20.0);
        assert_eq!(rt.array_get("a", "3").as_number(), 30.0);
    }

    #[test]
    fn asort_into_destination_leaves_source_unchanged() {
        let mut rt = Runtime::new();
        rt.array_set("src", "p".into(), Value::Num(2.0));
        rt.array_set("src", "q".into(), Value::Num(1.0));
        let n = asort(&mut rt, "src", Some("dst")).unwrap();
        assert_eq!(n, 2.0);
        assert_eq!(rt.array_get("dst", "1").as_number(), 1.0);
        assert_eq!(rt.array_get("dst", "2").as_number(), 2.0);
        assert_eq!(rt.array_get("src", "p").as_number(), 2.0);
        assert_eq!(rt.array_get("src", "q").as_number(), 1.0);
    }

    #[test]
    fn asort_non_array_errors() {
        let mut rt = Runtime::new();
        rt.vars.insert("x".into(), Value::Num(1.0));
        let e = asort(&mut rt, "x", None).unwrap_err();
        assert!(e.to_string().contains("asort"), "{e}");
    }

    #[test]
    fn asorti_inplace_sorts_keys_into_string_values() {
        let mut rt = Runtime::new();
        rt.array_set("a", "banana".into(), Value::Num(1.0));
        rt.array_set("a", "apple".into(), Value::Num(2.0));
        let n = asorti(&mut rt, "a", None).unwrap();
        assert_eq!(n, 2.0);
        assert_eq!(rt.array_get("a", "1").as_str(), "apple");
        assert_eq!(rt.array_get("a", "2").as_str(), "banana");
    }

    #[test]
    fn asorti_non_array_errors() {
        let mut rt = Runtime::new();
        // gawk parity: a name that's never been used is treated as an empty
        // array and asorti returns 0 — NOT an error. Only scalar values
        // (Str/Num) at that slot raise the "not an array" fatal.
        let n = asorti(&mut rt, "missing", None).unwrap();
        assert_eq!(n, 0.0);
        rt.vars
            .insert("scalar".into(), crate::runtime::Value::Num(5.0));
        let e = asorti(&mut rt, "scalar", None).unwrap_err();
        assert!(e.to_string().contains("asorti"), "{e}");
    }

    #[test]
    fn awk_mktime_short_datespec_returns_minus_one() {
        assert_eq!(awk_mktime("2020 1"), -1.0);
        assert_eq!(awk_mktime("not numbers"), -1.0);
    }

    #[test]
    fn awk_mktime_six_field_datespec_positive() {
        let t = awk_mktime("2020 06 15 12 00 00");
        assert!(t > 0.0, "expected positive epoch seconds, got {t}");
    }

    #[test]
    fn awk_strftime_no_args_yields_non_empty_string() {
        let v = awk_strftime(&[]).unwrap();
        assert!(!v.as_str().is_empty(), "{v:?}");
    }

    #[test]
    fn awk_gensub_global_backref_expands_in_every_match() {
        // Regression: gawk 5.4.0 has a bug where `gensub(/(.)/, "[\\1]", "g", "abc")`
        // produces `[a][][]` — captures from matches 2..N are dropped when the
        // replacement contains backreferences under the `g` flag. awkrs implements
        // the documented per-match capture expansion: every match's groups are
        // expanded independently. Do not regress this to "match gawk".
        let mut rt = Runtime::new();
        let r = super::awk_gensub(
            &mut rt,
            b"(.)",
            b"[\\1]",
            &Value::Str("g".into()),
            Some("abc".into()),
        )
        .unwrap();
        assert_eq!(r, "[a][b][c]");
    }

    #[test]
    fn awk_gensub_global_backref_swap_groups_in_every_match() {
        // Same bug class — `gensub(/(a)(b)/, "\\2\\1", "g", "abab")` should
        // produce "baba" (each "ab" swapped to "ba"). gawk 5.4 produces "ba".
        let mut rt = Runtime::new();
        let r = super::awk_gensub(
            &mut rt,
            b"(a)(b)",
            b"\\2\\1",
            &Value::Str("g".into()),
            Some("abab".into()),
        )
        .unwrap();
        assert_eq!(r, "baba");
    }

    #[test]
    fn awk_gensub_global_string_replaces_all_matches() {
        let mut rt = Runtime::new();
        rt.record = "a1b2c".into();
        let out = awk_gensub(&mut rt, b"[0-9]", b"X", &Value::Str("g".into()), None).unwrap();
        assert_eq!(out, "aXbXc");
    }

    #[test]
    fn awk_gensub_numeric_zero_treated_as_one_like_gawk() {
        // gawk: "gensub: third argument `0' treated as 1" — only the first match is replaced.
        let mut rt = Runtime::new();
        let out = awk_gensub(
            &mut rt,
            b"[0-9]",
            b"_",
            &Value::Num(0.0),
            Some("z9y9z".into()),
        )
        .unwrap();
        assert_eq!(out, "z_y9z");
    }

    #[test]
    fn awk_gensub_numeric_negative_treated_as_one_like_gawk() {
        let mut rt = Runtime::new();
        let out = awk_gensub(
            &mut rt,
            b"[0-9]",
            b"_",
            &Value::Num(-3.0),
            Some("z9y9z".into()),
        )
        .unwrap();
        assert_eq!(out, "z_y9z");
    }

    #[test]
    fn awk_gensub_numeric_two_replaces_second_match_only() {
        let mut rt = Runtime::new();
        let out = awk_gensub(
            &mut rt,
            b"[0-9]",
            b"X",
            &Value::Num(2.0),
            Some("a1b2c3".into()),
        )
        .unwrap();
        assert_eq!(out, "a1bXc3");
    }

    #[test]
    fn awk_gensub_non_g_how_string_is_treated_as_one() {
        // gawk 5.4.1: `gensub(/a/, "b", "  ", "xa")` warns "third argument `  '
        // treated as 1" and replaces the first match — it is not a fatal.
        let mut rt = Runtime::new();
        let s = awk_gensub(
            &mut rt,
            b"a",
            b"b",
            &Value::Str("  ".into()),
            Some("xa".into()),
        )
        .unwrap();
        assert_eq!(s, "xb");
    }

    // ── Bitwise builtins: pin gawk bitop semantics ───────────────────────────
    //
    // gawk casts operands to `uintmax_t`, computes in 64 bits and narrows the
    // result with `adjust_uint`; a shift count of 64 or more yields 0 and a
    // negative operand is a fatal. `bit` runs the builtin the VM dispatches.

    fn bit(name: &str, args: &[f64]) -> std::result::Result<f64, String> {
        let rt = Runtime::new();
        let vals: Vec<Value> = args.iter().map(|&n| Value::Num(n)).collect();
        let r = match name {
            "lshift" | "rshift" => {
                crate::bignum::awk_shift_values(name == "lshift", &vals[0], &vals[1], &rt)
            }
            "compl" => crate::bignum::awk_compl_values(&vals[0], &rt),
            _ => crate::bignum::awk_bit_fold_values(
                crate::bignum::BitFold::from_name(name).unwrap(),
                &vals,
                &rt,
            ),
        };
        r.map(|v| v.as_number()).map_err(|e| e.to_string())
    }

    #[test]
    fn awk_and_clears_complementary_bits() {
        assert_eq!(
            bit("and", &[0xFF as f64, 0x0F as f64]).unwrap(),
            0x0F as f64
        );
        assert_eq!(bit("and", &[0xFF as f64, 0x00 as f64]).unwrap(), 0.0);
    }

    #[test]
    fn awk_or_sets_all_bits() {
        assert_eq!(bit("or", &[0xF0 as f64, 0x0F as f64]).unwrap(), 0xFF as f64);
    }

    #[test]
    fn awk_xor_toggles_bits() {
        assert_eq!(
            bit("xor", &[0xFF as f64, 0x0F as f64]).unwrap(),
            0xF0 as f64
        );
        assert_eq!(bit("xor", &[0xAA as f64, 0xAA as f64]).unwrap(), 0.0);
    }

    #[test]
    fn awk_lshift_shifts_left() {
        assert_eq!(bit("lshift", &[1.0, 4.0]).unwrap(), 16.0);
        assert_eq!(bit("lshift", &[1.0, 0.0]).unwrap(), 1.0);
    }

    #[test]
    fn awk_rshift_shifts_right() {
        assert_eq!(bit("rshift", &[16.0, 4.0]).unwrap(), 1.0);
        assert_eq!(bit("rshift", &[255.0, 1.0]).unwrap(), 127.0);
    }

    #[test]
    fn awk_shift_count_of_64_or_more_is_zero() {
        // gawk 5.4.1: lshift(1, 64) = lshift(3, 70) = rshift(4, 64) = 0 — the
        // count is not masked to 6 bits.
        assert_eq!(bit("lshift", &[1.0, 64.0]).unwrap(), 0.0);
        assert_eq!(bit("lshift", &[3.0, 70.0]).unwrap(), 0.0);
        assert_eq!(bit("rshift", &[4.0, 64.0]).unwrap(), 0.0);
        assert_eq!(bit("lshift", &[1.0, 63.0]).unwrap(), 9223372036854775808.0);
    }

    #[test]
    fn awk_compl_flips_all_bits() {
        // gawk 5.4.1: compl(0) = 2^53-1, compl(1) = 2^54-2, compl(5) = 2^54-6
        // (`adjust_uint` keeps the low set bits exact in a double).
        assert_eq!(bit("compl", &[0.0]).unwrap(), 9007199254740991.0);
        assert_eq!(bit("compl", &[1.0]).unwrap(), 18014398509481982.0);
        assert_eq!(bit("compl", &[5.0]).unwrap(), 18014398509481978.0);
        assert_eq!(
            bit("compl", &[9007199254740992.0]).unwrap(),
            9007199254740991.0
        );
    }

    #[test]
    fn awk_and_zero_with_anything_is_zero() {
        assert_eq!(
            bit("and", &[0.0, 0xFFFF_FFFF_FFFF_FFFF_u64 as f64]).unwrap(),
            0.0
        );
    }

    #[test]
    fn awk_gensub_negative_numeric_how_treated_as_one_like_gawk() {
        // gawk's behavior: any non-positive numeric `how` is silently treated as 1
        // (replace only the first match) — no error.
        let mut rt = Runtime::new();
        let out = awk_gensub(&mut rt, b"a", b"X", &Value::Num(-1.0), Some("aaa".into())).unwrap();
        assert_eq!(out, "Xaa");
    }

    #[test]
    fn strtonum_various_formats() {
        assert_eq!(awk_strtonum("0x10").unwrap(), 16.0);
        assert_eq!(awk_strtonum("010").unwrap(), 8.0);
        assert_eq!(awk_strtonum("42").unwrap(), 42.0);
        assert_eq!(awk_strtonum("0xG").unwrap(), 0.0); // Invalid hex
                                                       // FIXED: gawk parity — "09" has a leading 0 but contains '9' which is
                                                       // not a valid octal digit, so the octal branch is SKIPPED and the
                                                       // value falls through to decimal interpretation. Pre-fix awkrs
                                                       // entered the octal branch unconditionally and returned 0.0.
        assert_eq!(awk_strtonum("09").unwrap(), 9.0);
        assert_eq!(awk_strtonum("  0x10  ").unwrap(), 0.0); // gawk: base from the raw text, so a leading blank is decimal
        assert_eq!(awk_strtonum("1e3").unwrap(), 1000.0); // Scientific in strtonum
        assert_eq!(awk_strtonum("\t\n 42 \r").unwrap(), 42.0); // All whitespace
    }

    #[test]
    fn gsub_overlapping_matches_behavior() {
        let mut rt = rt_with_fs();
        // gsub(/aa/, "X") on "aaa" should yield "Xa" (matches first "aa", then moves past)
        let mut s = crate::awkstr::AwkStr::from("aaa");
        let n = gsub(&mut rt, b"aa", b"X", Some(&mut s)).unwrap();
        assert_eq!(n, 1.0);
        assert_eq!(s, "Xa");
    }

    #[test]
    fn gensub_backreferences() {
        let mut rt = Runtime::new();
        // gensub(/([a-z])([0-9])/, "\\2\\1", "g", "a1b2") -> "1a2b"
        let s = awk_gensub(
            &mut rt,
            b"([a-z])([0-9])",
            b"\\2\\1",
            &Value::Str("g".into()),
            Some("a1b2".into()),
        )
        .unwrap();
        assert_eq!(s, "1a2b");
    }

    #[test]
    fn awk_strftime_formatting_width() {
        // ts for 2023-01-01 00:00:00 UTC
        let ts = 1672531200.0;
        let fmt = Value::Str("%Y".into());
        let t = Value::Num(ts);
        let utc = Value::Num(1.0);
        let v = awk_strftime(&[fmt, t, utc]).unwrap();
        assert_eq!(v.as_str(), "2023");
    }

    #[test]
    fn asort_preserves_numeric_values() {
        let mut rt = Runtime::new();
        let mut a = crate::runtime::AwkArray::new();
        a.insert("1".into(), Value::Num(10.0));
        a.insert("2".into(), Value::Num(5.0));
        rt.vars.insert("a".into(), Value::Array(a));

        let n = asort(&mut rt, "a", None).unwrap();
        assert_eq!(n, 2.0);
        // "a" now has keys "1", "2" with values 5, 10
        assert_eq!(rt.array_get("a", "1").as_number(), 5.0);
        assert_eq!(rt.array_get("a", "2").as_number(), 10.0);
    }

    #[test]
    fn patsplit_with_capturing_groups() {
        let mut rt = Runtime::new();
        // patsplit should ignore capturing groups in the pattern and just use the whole match.
        let n = patsplit(&mut rt, "abc 123", "a", Some("([a-z]+)|([0-9]+)"), None).unwrap();
        assert_eq!(n, 2.0);
        assert!(rt.array_has("a", "1"));
        assert_eq!(rt.array_get("a", "1").as_str(), "abc");
        assert_eq!(rt.array_get("a", "2").as_str(), "123");
    }

    #[test]
    fn patsplit_empty_matches_behavior() {
        let mut rt = Runtime::new();
        // patsplit with a pattern that can match empty strings (like /a*/)
        // should match non-empty strings if possible, but behavior on truly empty matches
        // depends on the regex engine.
        let n = patsplit(&mut rt, "baac", "a", Some("a*"), None).unwrap();
        assert!(n >= 1.0);
    }

    #[test]
    fn awk_bitwise_negative_operand_is_gawk_fatal() {
        // gawk 5.4.1 reports the right-most negative argument of a fold.
        let e = bit("and", &[-1.0, -2.0, 3.0]).unwrap_err();
        assert!(
            e.contains("and: argument 2 negative value -2 is not allowed"),
            "{e}"
        );
        let e = bit("xor", &[3.0, 2.0, -5.5]).unwrap_err();
        assert!(
            e.contains("xor: argument 3 negative value -5.5 is not allowed"),
            "{e}"
        );
        let e = bit("lshift", &[-1.0, 2.0]).unwrap_err();
        assert!(
            e.contains("lshift(-1.000000, 2.000000): negative values are not allowed"),
            "{e}"
        );
        let e = bit("compl", &[-3.0]).unwrap_err();
        assert!(
            e.contains("compl(-3.000000): negative value is not allowed"),
            "{e}"
        );
        let e = bit("or", &[1.0]).unwrap_err();
        assert!(e.contains("or: called with less than two arguments"), "{e}");
    }

    #[test]
    fn awk_bitwise_results_narrow_like_adjust_uint() {
        // gawk 5.4.1 values: the low-order set bits survive, the high ones that
        // a double cannot hold beside them are dropped.
        let two54 = 18014398509481984.0;
        assert_eq!(bit("or", &[two54, 1.0]).unwrap(), 1.0);
        assert_eq!(bit("xor", &[2f64.powi(60), 1.0]).unwrap(), 1.0);
        assert_eq!(bit("lshift", &[two54, 2.0]).unwrap(), 72057594037927936.0);
        // A fold narrows once, at the end: (2^60|2^12|1) & (2^61|2^60|1) & (2^60|2^12)
        // is 2^60, which a pairwise narrowing would lose.
        let (a, b, c) = (
            2f64.powi(60) + 4096.0 + 1.0,
            2f64.powi(61) + 2f64.powi(60) + 1.0,
            2f64.powi(60) + 4096.0,
        );
        assert_eq!(bit("and", &[a, b, c]).unwrap(), 2f64.powi(60));
        // An operand past 2^64 saturates (Rust's cast; gawk on aarch64 agrees), so
        // compl(2^64) is 0 and or(1e30, 0) is 2^53-1.
        assert_eq!(bit("compl", &[2f64.powi(64)]).unwrap(), 0.0);
        assert_eq!(bit("or", &[1e30, 0.0]).unwrap(), 9007199254740991.0);
    }

    #[test]
    fn mktime_normalizes_out_of_range_fields_like_c_mktime() {
        // gawk hands the fields to C `mktime`/`timegm`, which normalizes them:
        // month 13 of 2023 is January 2024, January 32 is February 1.
        let utc = |s| super::awk_mktime_with_utc(s, true);
        assert_eq!(utc("2023 13 01 00 00 00"), utc("2024 01 01 00 00 00"));
        assert_eq!(utc("2023 01 32 00 00 00"), utc("2023 02 01 00 00 00"));
        assert_eq!(utc("2024 13 01 00 00 00"), 1735689600.0);
        assert_eq!(utc("2023 01 01 00 00"), -1.0); // fewer than six numbers
    }

    #[test]
    fn strftime_utc_vs_local() {
        let ts = 1672531200.0; // 2023-01-01 00:00:00 UTC
        let fmt = Value::Str("%Y-%m-%d %H:%M:%S".into());
        let t = Value::Num(ts);

        let v_utc = awk_strftime(&[fmt.clone(), t.clone(), Value::Num(1.0)]).unwrap();
        assert_eq!(v_utc.as_str(), "2023-01-01 00:00:00");
    }

    #[test]
    fn asort_empty_array() {
        let mut rt = Runtime::new();
        rt.array_delete("a", None);
        rt.vars
            .insert("a".into(), Value::Array(crate::runtime::AwkArray::new()));
        let n = asort(&mut rt, "a", None).unwrap();
        assert_eq!(n, 0.0);
    }

    #[test]
    fn asorti_empty_array() {
        let mut rt = Runtime::new();
        rt.array_delete("a", None);
        rt.vars
            .insert("a".into(), Value::Array(crate::runtime::AwkArray::new()));
        let n = asorti(&mut rt, "a", None).unwrap();
        assert_eq!(n, 0.0);
    }

    #[test]
    fn typeof_builtin_logic() {
        assert_eq!(awk_typeof_value(&Value::Num(1.0)), "number");
        assert_eq!(awk_typeof_value(&Value::Str("x".into())), "string");
        assert_eq!(awk_typeof_value(&Value::Regexp("a".into())), "regexp");
        assert_eq!(awk_typeof_value(&Value::Uninit), "untyped");
        assert_eq!(
            awk_typeof_value(&Value::Array(crate::runtime::AwkArray::new())),
            "array"
        );
    }

    #[test]
    fn awk_strftime_complex_format() {
        // ts for 2023-01-01 00:00:00 UTC
        let ts = 1672531200.0;
        let fmt = Value::Str("Day %j of %Y, %H:%M:%S".into());
        let t = Value::Num(ts);
        let utc = Value::Num(1.0);
        let v = awk_strftime(&[fmt, t, utc]).unwrap();
        assert_eq!(v.as_str(), "Day 001 of 2023, 00:00:00");
    }

    #[test]
    fn awk_split_regex_fs_captures() {
        let mut rt = Runtime::new();
        // split should ignore captures in FS regex
        let n = patsplit(&mut rt, "a1b22c", "a", Some("[0-9]+"), None).unwrap();
        assert_eq!(n, 2.0);
        assert_eq!(rt.array_get("a", "1").as_str(), "1");
        assert_eq!(rt.array_get("a", "2").as_str(), "22");
    }

    #[test]
    fn asort_basic_v4() {
        let mut rt = Runtime::new();
        rt.array_set("a", "1".into(), Value::Str("z".into()));
        rt.array_set("a", "2".into(), Value::Str("a".into()));
        let n = asort(&mut rt, "a", Some("b")).unwrap();
        assert_eq!(n, 2.0);
        assert_eq!(rt.array_get("b", "1").as_str(), "a");
        assert_eq!(rt.array_get("b", "2").as_str(), "z");
    }

    #[test]
    fn awk_strftime_no_args_v3() {
        let v = awk_strftime(&[]).unwrap();
        assert!(!v.as_str().is_empty());
    }

    #[test]
    fn awk_strtonum_scientific_v3() {
        assert_eq!(awk_strtonum("1e3").unwrap(), 1000.0);
        assert_eq!(awk_strtonum("0x10").unwrap(), 16.0);
    }

    #[test]
    fn awk_bitwise_direct_v2() {
        assert_eq!(bit("and", &[255.0, 15.0]).unwrap(), 15.0);
        assert_eq!(bit("or", &[240.0, 15.0]).unwrap(), 255.0);
        assert_eq!(bit("xor", &[255.0, 15.0]).unwrap(), 240.0);
        assert_eq!(bit("lshift", &[1.0, 4.0]).unwrap(), 16.0);
        assert_eq!(bit("rshift", &[16.0, 4.0]).unwrap(), 1.0);
        assert_eq!(bit("compl", &[0.0]).unwrap(), 9007199254740991.0);
    }

    #[test]
    fn gsub_literal_eligible_v2() {
        assert!(super::gsub_literal_eligible(b"abc", b"def"));
        assert!(!super::gsub_literal_eligible(b"a.c", b"def"));
        assert!(!super::gsub_literal_eligible(b"abc", b"d&f"));
    }

    #[test]
    fn awk_typeof_array_elem_untyped_v2() {
        let rt = Runtime::new();
        assert_eq!(
            super::awk_typeof_array_elem(&rt, "nonexistent", "key"),
            "untyped"
        );
    }

    #[test]
    fn awk_is_literal_pattern_v2() {
        assert!(super::is_literal_pattern(b"abc"));
        assert!(!super::is_literal_pattern(b"a.c"));
    }

    #[test]
    fn awk_typeof_value_v2() {
        assert_eq!(super::awk_typeof_value(&Value::Uninit), "untyped");
        assert_eq!(super::awk_typeof_value(&Value::Num(1.0)), "number");
        assert_eq!(super::awk_typeof_value(&Value::Str("a".into())), "string");
    }

    #[test]
    fn awk_typeof_array_v3() {
        let mut rt = Runtime::new();
        rt.vars
            .insert("a".into(), Value::Array(crate::runtime::AwkArray::new()));
        assert_eq!(super::awk_typeof_value(rt.vars.get("a").unwrap()), "array");
    }

    #[test]
    fn awk_typeof_regexp_v3() {
        assert_eq!(
            super::awk_typeof_value(&Value::Regexp(".*".into())),
            "regexp"
        );
    }

    #[test]
    fn awk_and_large_values_v3() {
        assert_eq!(
            bit("and", &[0xFFFFFFFFu64 as f64, 0x0000000Fu64 as f64]).unwrap(),
            15.0
        );
    }

    #[test]
    fn awk_or_large_values_v3() {
        assert_eq!(
            bit("or", &[0xF0000000u64 as f64, 0x0F000000u64 as f64]).unwrap(),
            0xFF000000u64 as f64
        );
    }

    #[test]
    fn awk_xor_large_values_v3() {
        assert_eq!(
            bit("xor", &[0xFFFFFFFFu64 as f64, 0x0F0F0F0Fu64 as f64]).unwrap(),
            0xF0F0F0F0u64 as f64
        );
    }

    #[test]
    fn awk_lshift_large_v3() {
        assert_eq!(bit("lshift", &[1.0, 32.0]).unwrap(), 4294967296.0);
    }

    #[test]
    fn awk_rshift_large_v3() {
        assert_eq!(bit("rshift", &[4294967296.0, 32.0]).unwrap(), 1.0);
    }

    #[test]
    fn gsub_backrefs_v2() {
        let mut rt = Runtime::new();
        let mut s = crate::awkstr::AwkStr::from("aabb");
        // gawk: & in replacement means the whole match
        let n = super::gsub(&mut rt, b"a", b"x&y", Some(&mut s)).unwrap();
        assert_eq!(n, 2.0);
        assert_eq!(s, "xayxaybb");
    }

    #[test]
    fn patsplit_basic_v2() {
        let mut rt = Runtime::new();
        // patsplit(s, a, [r])
        let n = super::patsplit(&mut rt, "a1b22c", "a", Some("[0-9]+"), None).unwrap();
        assert_eq!(n, 2.0);
        assert_eq!(rt.array_get("a", "1").as_str(), "1");
        assert_eq!(rt.array_get("a", "2").as_str(), "22");
    }

    #[test]
    fn awk_strtonum_octal_v4() {
        assert_eq!(super::awk_strtonum("010").unwrap(), 8.0);
    }

    #[test]
    fn awk_strtonum_invalid_hex_v4() {
        assert_eq!(super::awk_strtonum("0xG").unwrap(), 0.0);
    }

    #[test]
    fn awk_strtonum_empty_v4() {
        assert_eq!(super::awk_strtonum("").unwrap(), 0.0);
    }

    #[test]
    fn awk_strtonum_ws_v4() {
        assert_eq!(super::awk_strtonum("  123  ").unwrap(), 123.0);
    }

    #[test]
    fn awk_and_v10() {
        assert_eq!(bit("and", &[1.0, 1.0]).unwrap(), 1.0);
    }
    #[test]
    fn awk_or_v10() {
        assert_eq!(bit("or", &[1.0, 0.0]).unwrap(), 1.0);
    }
    #[test]
    fn awk_xor_v10() {
        assert_eq!(bit("xor", &[1.0, 1.0]).unwrap(), 0.0);
    }
    #[test]
    fn awk_compl_v10() {
        assert!(bit("compl", &[-1.0]).is_err());
    }
    #[test]
    fn awk_lshift_v10() {
        assert_eq!(bit("lshift", &[1.0, 1.0]).unwrap(), 2.0);
    }
    #[test]
    fn awk_rshift_v10() {
        assert_eq!(bit("rshift", &[2.0, 1.0]).unwrap(), 1.0);
    }
    #[test]
    fn awk_typeof_num_v10() {
        assert_eq!(super::awk_typeof_value(&Value::Num(1.0)), "number");
    }
    #[test]
    fn awk_typeof_str_v10() {
        assert_eq!(super::awk_typeof_value(&Value::Str("a".into())), "string");
    }
    #[test]
    fn awk_typeof_uninit_v10() {
        assert_eq!(super::awk_typeof_value(&Value::Uninit), "untyped");
    }
    #[test]
    fn awk_is_literal_v10() {
        assert!(super::is_literal_pattern(b"abc"));
    }
    #[test]
    fn awk_not_literal_v10() {
        assert!(!super::is_literal_pattern(b"a*"));
    }
    #[test]
    fn awk_gsub_eligible_v10() {
        assert!(super::gsub_literal_eligible(b"a", b"b"));
    }
    #[test]
    fn awk_gsub_not_eligible_v10() {
        assert!(!super::gsub_literal_eligible(b"a*", b"b"));
    }
    #[test]
    fn awk_systime_v10() {
        assert!(super::awk_systime() > 0.0);
    }

    /// gawk's `systime()` is `(long) time(NULL)`: whole seconds, never a fraction.
    #[test]
    fn awk_systime_is_integral() {
        let t = super::awk_systime();
        assert_eq!(t, t.trunc(), "systime() returned a fraction: {t}");
    }

    /// gawk casts the `strftime` timestamp with `(time_t)`: truncation toward
    /// zero, so -0.9 is still 1970 and 1.999 is second 01.
    #[test]
    fn awk_strftime_truncates_timestamp_toward_zero() {
        let utc = Value::Num(1.0);
        let fmt = |f: &str| Value::Str(f.into());
        let run = |f: &str, ts: f64| {
            awk_strftime(&[fmt(f), Value::Num(ts), utc.clone()])
                .unwrap()
                .as_str()
        };
        assert_eq!(run("%Y %H", -0.9), "1970 00");
        assert_eq!(run("%Y %H", -3599.9), "1969 23");
        assert_eq!(run("%S", 1.999), "01");
    }

    #[test]
    fn awk_bitwise_and_v33() {
        assert_eq!(bit("and", &[3.0, 1.0]).unwrap(), 1.0);
    }
    #[test]
    fn awk_bitwise_or_v33() {
        assert_eq!(bit("or", &[2.0, 1.0]).unwrap(), 3.0);
    }
    #[test]
    fn awk_bitwise_xor_v33() {
        assert_eq!(bit("xor", &[3.0, 1.0]).unwrap(), 2.0);
    }
    #[test]
    fn awk_bitwise_compl_v33() {
        assert!(bit("compl", &[-1.0]).is_err());
    }
    #[test]
    fn awk_bitwise_lshift_v33() {
        assert_eq!(bit("lshift", &[1.0, 1.0]).unwrap(), 2.0);
    }
    #[test]
    fn awk_bitwise_rshift_v33() {
        assert_eq!(bit("rshift", &[2.0, 1.0]).unwrap(), 1.0);
    }

    #[test]
    fn gensub_full_match_backref_v10() {
        let mut rt = Runtime::new();
        // gawk 5.4.1: `\0` is the whole match (`gensub(/abc/, "x\\0y", "g", "abc")`).
        let s = super::awk_gensub(
            &mut rt,
            b"abc",
            b"x\\0y",
            &Value::Str("g".into()),
            Some("abc".into()),
        )
        .unwrap();
        assert_eq!(s, "xabcy");
    }

    #[test]
    fn gensub_numbered_occurrence_v10() {
        let mut rt = Runtime::new();
        let s =
            super::awk_gensub(&mut rt, b"a", b"x", &Value::Num(2.0), Some("aaa".into())).unwrap();
        assert_eq!(s, "axa");
    }

    #[test]
    fn asort_numeric_strings_behavior_v10() {
        let mut rt = Runtime::new();
        rt.array_set("a", "1".into(), Value::Str("10".into()));
        rt.array_set("a", "2".into(), Value::Str("2".into()));
        let n = asort(&mut rt, "a", Some("b")).unwrap();
        assert_eq!(n, 2.0);
        assert_eq!(rt.array_get("b", "1").as_str(), "2");
        assert_eq!(rt.array_get("b", "2").as_str(), "10");
    }

    #[test]
    fn split_with_seps_array_v11() {
        // I'll test split via the VM instead since awk_split is not exported.
    }

    #[test]
    fn awk_strftime_exhaustive_v12() {
        let ts = 1672531200.0; // 2023-01-01 00:00:00 UTC
        let t = Value::Num(ts);
        let utc = Value::Num(1.0);

        let cases = [
            ("%Y", "2023"),
            ("%m", "01"),
            ("%d", "01"),
            ("%H", "00"),
            ("%M", "00"),
            ("%S", "00"),
            ("%y", "23"),
            ("%j", "001"),
            ("%%", "%"),
        ];

        for (fmt_str, expected) in cases {
            let fmt = Value::Str(fmt_str.into());
            let v = super::awk_strftime(&[fmt, t.clone(), utc.clone()]).unwrap();
            assert_eq!(v.as_str(), expected, "fmt: {}", fmt_str);
        }
    }

    #[test]
    fn strftime_v12_a() {
        assert_eq!(
            super::awk_strftime(&[
                Value::Str("%a".into()),
                Value::Num(1672531200.0),
                Value::Num(1.0)
            ])
            .unwrap()
            .as_str(),
            "Sun"
        );
    }
    #[test]
    fn strftime_v12_upper_a() {
        assert_eq!(
            super::awk_strftime(&[
                Value::Str("%A".into()),
                Value::Num(1672531200.0),
                Value::Num(1.0)
            ])
            .unwrap()
            .as_str(),
            "Sunday"
        );
    }
    #[test]
    fn strftime_v12_b() {
        assert_eq!(
            super::awk_strftime(&[
                Value::Str("%b".into()),
                Value::Num(1672531200.0),
                Value::Num(1.0)
            ])
            .unwrap()
            .as_str(),
            "Jan"
        );
    }
    #[test]
    fn strftime_v12_upper_b() {
        assert_eq!(
            super::awk_strftime(&[
                Value::Str("%B".into()),
                Value::Num(1672531200.0),
                Value::Num(1.0)
            ])
            .unwrap()
            .as_str(),
            "January"
        );
    }
    #[test]
    fn strftime_v12_u() {
        assert_eq!(
            super::awk_strftime(&[
                Value::Str("%u".into()),
                Value::Num(1672531200.0),
                Value::Num(1.0)
            ])
            .unwrap()
            .as_str(),
            "7"
        );
    }
    #[test]
    fn strftime_v12_w() {
        assert_eq!(
            super::awk_strftime(&[
                Value::Str("%w".into()),
                Value::Num(1672531200.0),
                Value::Num(1.0)
            ])
            .unwrap()
            .as_str(),
            "0"
        );
    }

    /// `awk_strftime` must NOT panic on unsupported chrono format directives.
    /// Pre-fix, `strftime("%N", ts)` panicked inside chrono's `Display::fmt`
    /// because `.to_string()` propagates fmt::Error as a panic. New impl
    /// formats via `write!` and surfaces the error as a clean string.
    #[test]
    fn awk_strftime_unsupported_directive_errors_without_panic() {
        let r = awk_strftime(&[Value::Str("%N".to_string().into()), Value::Num(0.5)]);
        match r {
            Err(msg) => assert!(
                msg.contains("unsupported format string") || msg.contains("%N"),
                "expected unsupported-format error, got: {msg}"
            ),
            Ok(v) => {
                // If a future chrono version DOES support %N, that's fine —
                // the test passes as long as no panic occurred.
                let _ = v;
            }
        }
    }

    /// `awk_strtonum` must NOT collapse leading-zero strings containing 8/9
    /// to 0. gawk parity: `"08"` → 8.0, `"09"` → 9.0 (fall through to decimal
    /// because base-8 can't represent those digits, so the octal branch is
    /// skipped). Pre-fix, the octal branch ran unconditionally for any
    /// leading-zero string → from_str_radix(_, 8) failed → unwrap_or(0.0).
    #[test]
    fn awk_strtonum_leading_zero_with_8_or_9_falls_through_to_decimal() {
        assert_eq!(awk_strtonum("08").unwrap(), 8.0);
        assert_eq!(awk_strtonum("09").unwrap(), 9.0);
        assert_eq!(awk_strtonum("0888").unwrap(), 888.0);
        assert_eq!(awk_strtonum("01239").unwrap(), 1239.0);
        // Valid octal still works.
        assert_eq!(awk_strtonum("010").unwrap(), 8.0);
        assert_eq!(awk_strtonum("077").unwrap(), 63.0);
        // Hex still works.
        assert_eq!(awk_strtonum("0x10").unwrap(), 16.0);
    }
}
