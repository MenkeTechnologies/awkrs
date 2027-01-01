//! Stack-based virtual machine that executes compiled bytecode.

use crate::ast::{BinOp, IncDecOp};
use crate::awkstr::AwkStr;
use crate::bignum;
use crate::builtins;
use crate::bytecode::*;
use crate::error::{Error, Result};
use crate::flow::Flow;
use crate::format;
use crate::runtime::{sorted_in_mode, value_to_float, Runtime, SortedInMode, Value};
use crate::runtime::{AwkArray, AwkMap};
use rug::ops::Pow as _;
use rug::Float;
use std::borrow::Cow;
use std::cell::RefCell;
use std::cmp::Ordering;
use std::io::{self, Write};
use std::mem;

/// Max interned identifier length resolved via stack buffer (`with_short_pool_name_mut`).
const POOL_NAME_STACK_MAX: usize = 128;

/// Prefix of the hidden global that holds a function frame's array while a
/// builtin that fills an array by name works on it (see
/// [`VmCtx::bind_array_arg`]). The NUL keeps it out of any awk program's reach.
const FRAME_ARRAY_PREFIX: &str = "\0frame-array:";

// ── VM context ──────────────────────────────────────────────────────────────

struct ForInState {
    keys: Vec<AwkStr>,
    index: usize,
}

/// A user function's activation: its parameters and locals by name.
#[derive(Default)]
struct Frame {
    vars: AwkMap<String, Value>,
    /// Parameters bound to an array of the caller (or to an untyped variable,
    /// which the callee may make one), and where it lives. Such a parameter
    /// holds `Uninit` in `vars`; [`VmCtx::local`] follows the reference. awk
    /// passes arrays by reference, so the callee, the caller and every other
    /// name for the array see each other's changes at once.
    refs: Vec<(String, Home)>,
}

/// The storage an array parameter stands for: a variable of a lower frame
/// (index into `VmCtx::locals`) or a global, and the subscripts down to the
/// subarray when an element was passed. Never another parameter's reference.
#[derive(Clone)]
struct Home {
    frame: Option<usize>,
    name: String,
    path: Vec<Vec<u8>>,
}

impl Frame {
    fn home(&self, name: &str) -> Option<&Home> {
        self.refs.iter().find(|(p, _)| p == name).map(|(_, h)| h)
    }
}

static UNINIT: Value = Value::Uninit;

/// `VmCtx` — see fields for the structure layout.
pub struct VmCtx<'a> {
    /// `cp` field.
    pub cp: &'a CompiledProgram,
    /// `rt` field.
    pub rt: &'a mut Runtime,
    locals: Vec<Frame>,
    in_function: bool,
    print_out: Option<&'a mut Vec<String>>,
    for_in_iters: Vec<ForInState>,
    stack: Vec<Value>,
    /// Elements copied out by `Op::ElemBind` and not yet stored back: the
    /// array name, the subscripts, and the hidden variable holding the copy.
    elem_binds: Vec<(String, Vec<Vec<u8>>, u32)>,
}

impl<'a> VmCtx<'a> {
    /// `new` — see implementation for the contract.
    pub fn new(cp: &'a CompiledProgram, rt: &'a mut Runtime) -> Self {
        // Take the pre-allocated stack from Runtime to avoid per-call malloc.
        let mut stack = std::mem::take(&mut rt.vm_stack);
        stack.clear();
        Self {
            cp,
            rt,
            locals: Vec::new(),
            in_function: false,
            print_out: None,
            for_in_iters: Vec::new(),
            stack,
            elem_binds: Vec::new(),
        }
    }
    /// `with_print_capture` — see implementation for the contract.
    pub fn with_print_capture(
        cp: &'a CompiledProgram,
        rt: &'a mut Runtime,
        out: &'a mut Vec<String>,
    ) -> Self {
        let mut stack = std::mem::take(&mut rt.vm_stack);
        stack.clear();
        Self {
            cp,
            rt,
            locals: Vec::new(),
            in_function: false,
            print_out: Some(out),
            for_in_iters: Vec::new(),
            stack,
            elem_binds: Vec::new(),
        }
    }

    /// Return the stack buffer to Runtime for reuse.
    fn recycle(mut self) {
        self.stack.clear();
        self.rt.vm_stack = std::mem::take(&mut self.stack);
    }

    fn emit_print(&mut self, s: &[u8]) {
        if let Some(buf) = self.print_out.as_mut() {
            buf.push(String::from_utf8_lossy(s).into_owned());
        } else {
            self.rt.print_buf.extend_from_slice(s);
        }
    }

    fn emit_flush(&mut self) -> Result<()> {
        if self.print_out.is_none() {
            flush_print_buf(&mut self.rt.print_buf)?;
            std::io::stdout().flush().map_err(Error::Io)?;
        }
        Ok(())
    }

    /// The innermost function frame's parameter or local `name`, if it binds
    /// one. An array parameter is followed to the caller's array.
    fn local(&self, name: &str) -> Option<&Value> {
        let frame = self.locals.last()?;
        let Some(home) = frame.home(name) else {
            return frame.vars.get(name);
        };
        // Only an array is shared: a scalar stored there after the call began
        // is no concern of the parameter.
        let shared = self.home_value(home);
        Some(
            shared
                .filter(|v| matches!(v, Value::Array(_)))
                .unwrap_or(&UNINIT),
        )
    }

    /// What `home` holds now, or `None` when it does not exist.
    fn home_value(&self, home: &Home) -> Option<&Value> {
        let root = match home.frame {
            Some(i) => self.locals[i].vars.get(&home.name),
            None => self.rt.get_global_var(&home.name),
        };
        home.path.iter().fold(root, |v, key| match v {
            Some(Value::Array(a)) => a.get_bytes(key),
            _ => None,
        })
    }

    /// [`Self::local`], to store into. Elements deleted on the way down to a
    /// referenced subarray are created again.
    fn local_mut(&mut self, name: &str) -> Option<&mut Value> {
        let (frame, lower) = self.locals.split_last_mut()?;
        let Some(home) = frame
            .refs
            .iter()
            .position(|(p, _)| p == name)
            .map(|i| &frame.refs[i].1)
        else {
            return frame.vars.get_mut(name);
        };
        let mut v = match home.frame {
            Some(i) => lower[i].vars.get_mut(&home.name)?,
            None => self.rt.global_slot_mut(&home.name),
        };
        for key in &home.path {
            if matches!(v, Value::Uninit) {
                *v = Value::Array(AwkArray::new());
            }
            let Value::Array(a) = v else { return None };
            if !a.contains_key_bytes(key) {
                a.insert_bytes(key, Value::Uninit);
            }
            v = a.get_mut_bytes(key)?;
        }
        Some(v)
    }

    /// Where the variable `name` lives when it is an array or still untyped,
    /// so a call can bind a parameter to it; `None` for a scalar.
    fn home_of(&self, name: &str) -> Option<Home> {
        if let Some(frame) = self.locals.last() {
            if let Some(home) = frame.home(name) {
                return Some(home.clone());
            }
            if let Some(v) = frame.vars.get(name) {
                return matches!(v, Value::Array(_) | Value::Uninit).then(|| Home {
                    frame: Some(self.locals.len() - 1),
                    name: name.to_string(),
                    path: Vec::new(),
                });
            }
        }
        // The compiler gives a slot only to a name that is never an array.
        let shareable = !self.cp.slot_map.contains_key(name)
            && matches!(
                self.rt.get_global_var(name),
                None | Some(Value::Array(_) | Value::Uninit)
            );
        shareable.then(|| Home {
            frame: None,
            name: name.to_string(),
            path: Vec::new(),
        })
    }

    /// A builtin named the global scalar `name` as its target without storing
    /// to it (`sub` with no match, `getline var` at end of input): it is still
    /// referenced, so an untyped slot becomes gawk's "unassigned".
    fn touch_global_scalar(&mut self, name: &str) {
        let is_local = self.local(name).is_some();
        if let (false, Some(&slot)) = (is_local, self.cp.slot_map.get(name)) {
            self.rt.touch_slot(slot as usize);
        }
    }

    /// Scalar read for locals/slots/globals: [`Cow::Borrowed`] when stored (no clone);
    /// [`Cow::Owned`] for synthesized scalars (`NR`, `NF`, …) or missing globals.
    pub(crate) fn var_value_cow(&mut self, name: &str) -> Cow<'_, Value> {
        if self.local(name).is_some() {
            return Cow::Borrowed(self.local(name).expect("just checked"));
        }
        if let Some(&slot) = self.cp.slot_map.get(name) {
            return Cow::Borrowed(&self.rt.slots[slot as usize]);
        }
        // `NF` is synthesized from the record (`nf()`), not `vars["NF"]` (matches legacy `get_var`).
        if name == "NF" {
            return Cow::Owned(Value::Num(self.rt.nf() as f64));
        }
        if let Some(v) = self.rt.get_global_var(name) {
            return Cow::Borrowed(v);
        }
        match name {
            "NR" => Cow::Owned(Value::Num(self.rt.nr)),
            "FNR" => Cow::Owned(Value::Num(self.rt.fnr)),
            "FILENAME" => Cow::Owned(Value::Str(self.rt.filename.clone().into())),
            _ => Cow::Owned(Value::Uninit),
        }
    }

    fn get_var(&mut self, name: &str) -> Value {
        match self.var_value_cow(name) {
            Cow::Borrowed(v) => v.clone(),
            Cow::Owned(v) => v,
        }
    }

    /// `arr[key]` — `SYMTAB` uses live global/slot resolution (gawk lvalue
    /// semantics). Function parameters that are arrays live in the current
    /// frame (`self.locals.last()`); consult them first so writes/reads
    /// through a by-reference array param hit the caller's data.
    fn array_elem_get(&self, name: &str, key: &str) -> Value {
        if name == "SYMTAB" {
            return self.rt.symtab_elem_get(key);
        }
        // The current (innermost) frame's array param or local with this
        // name — POSIX array call-by-reference for user functions. A local
        // that is not (yet) an array holds no elements; the global of the same
        // name is out of scope.
        if let Some(local) = self.local(name) {
            return match local {
                Value::Array(a) => match a.get(key) {
                    Some(Value::Num(n)) => Value::Num(*n),
                    Some(v) => v.clone(),
                    None => Value::Str(String::new().into()),
                },
                _ => Value::Uninit,
            };
        }
        self.rt.array_get(name, key)
    }

    /// Frame-aware `a[k]` read with POSIX auto-vivification, in one hash lookup
    /// when the element is already there.
    ///
    /// Vivifies where the array actually lives. The spelled-out form tested and
    /// created the entry in the *globals* and only then looked the value up
    /// frame-aware, so reading a missing key from an array passed into a user
    /// function left a stray global behind under the parameter's name — awk,
    /// gawk and mawk all leave the global untouched.
    /// `a[k]` as an rvalue, creating the element POSIX says the read brings into
    /// existence. Byte subscript — see [`crate::runtime::Runtime::array_key_bytes_in`].
    fn array_elem_get_vivify_bytes(&mut self, name: &str, key: &[u8]) -> Value {
        if name == "SYMTAB" {
            return self.rt.symtab_elem_get(&String::from_utf8_lossy(key));
        }
        if let Some(slot) = self.local_mut(name) {
            // An unassigned local becomes an array by the read, as a global
            // does; a scalar one was already refused by the caller.
            if matches!(slot, Value::Uninit) {
                *slot = Value::Array(AwkArray::new());
            }
            if let Value::Array(a) = slot {
                if let Some(v) = a.get_bytes(key) {
                    return match v {
                        Value::Num(n) => Value::Num(*n),
                        other => other.clone(),
                    };
                }
                a.insert_bytes(key, Value::Uninit);
            }
            return Value::Uninit;
        }
        self.rt.array_get_vivify_bytes(name, key)
    }

    /// Frame-aware snapshot of an array's `(key, value)` pairs for the
    /// sort builtins (`asort` / `asorti`). Consults the innermost function frame
    /// first so an array passed by reference into a user function is found in the
    /// frame rather than falling through to the (empty) global by that name.
    ///
    /// Returns `Ok(Vec::new())` for unassigned names (gawk parity); a scalar
    /// at the same name is a fatal "`{name}` is not an array".
    fn array_pairs_for_sort(&self, name: &str, fn_name: &str) -> Result<Vec<(AwkStr, Value)>> {
        match self.local(name).or_else(|| self.rt.get_global_var(name)) {
            Some(Value::Array(a)) => Ok(a.iter().map(|(k, v)| (k.clone(), v.clone())).collect()),
            None | Some(Value::Uninit) => Ok(Vec::new()),
            _ => Err(Error::Runtime(format!(
                "{fn_name}: `{name}` is not an array"
            ))),
        }
    }

    /// Frame-aware array replace. The new array contents replace whatever
    /// lives at `name` — if `name` is bound in a local frame (function array
    /// param) the frame's slot is overwritten; otherwise the global var map
    /// receives the array. Mirrors the lookup order used by
    /// [`Self::array_pairs_for_sort`] so `asort` / `asorti` writeback hits the
    /// caller's storage.
    fn array_replace(&mut self, name: &str, pairs: Vec<(String, Value)>) {
        let mut new_map = crate::runtime::AwkArray::new();
        for (k, v) in pairs {
            new_map.insert(k, v);
        }
        if let Some(slot) = self.local_mut(name) {
            *slot = Value::Array(new_map);
            return;
        }
        self.rt.vars.insert(name.to_string(), Value::Array(new_map));
    }

    /// [`array_elem_set`](Self::array_elem_set) with a borrowed subscript, for
    /// the record-loop opcodes that already have the key text in hand. See
    /// [`crate::runtime::AwkArray::insert_str`] for what the borrow saves.
    /// [`Self::array_elem_set_str`] with a byte subscript.
    /// Returns the value the store replaced, if any.
    fn array_elem_set_bytes(&mut self, name: &str, key: &[u8], val: Value) -> Option<Value> {
        if name == "SYMTAB" {
            self.rt.symtab_elem_set(&String::from_utf8_lossy(key), val);
            return None;
        }
        // POSIX array call-by-reference: writes through a function array
        // param go to the current frame, not global vars.
        if let Some(slot) = self.local_mut(name) {
            if let Value::Array(a) = slot {
                return a.insert_bytes(key, val);
            }
            if matches!(slot, Value::Uninit) {
                let mut a = crate::runtime::AwkArray::new();
                a.insert_bytes(key, val);
                *slot = Value::Array(a);
                return None;
            }
        }
        self.rt.array_set_bytes(name, key, val)
    }

    /// [`Self::array_elem_get`] with a byte subscript.
    fn array_elem_get_bytes(&mut self, name: &str, key: &[u8]) -> Value {
        if let Some(local) = self.local(name) {
            return match local {
                Value::Array(a) => a.get_bytes(key).cloned().unwrap_or(Value::Uninit),
                _ => Value::Uninit,
            };
        }
        self.rt.array_get_bytes(name, key)
    }

    fn array_elem_set_str(&mut self, name: &str, key: &str, val: Value) {
        if name == "SYMTAB" {
            self.rt.symtab_elem_set(key, val);
            return;
        }
        // POSIX array call-by-reference: writes through a function array
        // param go to the current frame, not global vars.
        if let Some(slot) = self.local_mut(name) {
            if let Value::Array(a) = slot {
                a.insert_str(key, val);
                return;
            }
            if matches!(slot, Value::Uninit) {
                let mut a = crate::runtime::AwkArray::new();
                a.insert_str(key, val);
                *slot = Value::Array(a);
                return;
            }
        }
        self.rt.array_set_str(name, key, val);
    }

    /// Fused `a[$n] += <literal>` ([`crate::bytecode::Op::ArrayFieldAddConst`]),
    /// routed around the runtime's by-name fast path when `name` is bound in a
    /// function frame.
    ///
    /// The runtime helper writes straight into the global var map, so
    /// `function f(arr) { arr[$1] += 1.5 }` called as `f(A)` updated a global
    /// named `arr` and left `A` empty, where gawk, mawk and one-true-awk all
    /// update the caller's array. A local array (`function f(  loc)`) leaked
    /// the same way and accumulated across calls.
    fn array_field_add_delta(&mut self, name: &str, field: i32, delta: f64) -> Result<()> {
        if self.local(name).is_none() {
            self.rt.array_field_add_delta(name, field, delta);
            return Ok(());
        }
        let key = self.rt.field(field)?.as_str();
        let old = self.array_elem_get(name, &key);
        let rhs = if self.rt.bignum {
            Value::Mpfr(crate::bignum::literal_f64_to_mpfr(delta, self.rt))
        } else {
            Value::Num(delta)
        };
        let sum = apply_binop(BinOp::Add, &old, &rhs, self.rt.bignum, self.rt)?;
        self.array_elem_set_str(name, &key, sum);
        Ok(())
    }

    fn array_elem_set(&mut self, name: &str, key: String, val: Value) {
        if name == "SYMTAB" {
            self.rt.symtab_elem_set(&key, val);
            return;
        }
        // POSIX array call-by-reference: writes through a function array
        // param go to the current frame, not global vars.
        if let Some(slot) = self.local_mut(name) {
            if let Value::Array(a) = slot {
                a.insert(key, val);
                return;
            }
            // If the local was uninit (no value yet), promote to an
            // array — POSIX allows lazy array creation.
            if matches!(slot, Value::Uninit) {
                let mut a = crate::runtime::AwkArray::new();
                a.insert(key, val);
                *slot = Value::Array(a);
                return;
            }
        }
        self.rt.array_set(name, key, val);
    }

    /// Prepare the array argument `name` of a builtin that fills an array by
    /// name through the runtime (`split`, `patsplit`, `match`).
    ///
    /// Those builtins write the runtime's global map. When `name` is a
    /// parameter or local of the innermost function frame, its value is moved
    /// into the globals under a hidden name for the duration of the call and
    /// that name is returned (pass it to the builtin, then hand it to
    /// [`Self::unbind_array_arg`]); a global name is returned unchanged. Either
    /// way the target is an array afterwards, even when the builtin stores
    /// nothing into it.
    ///
    /// A scalar target is gawk's fatal "`func`: `nth` argument is not an
    /// array" (`split: second argument is not an array`).
    fn bind_array_arg(&mut self, name: &str, func: &str, nth: &str) -> Result<String> {
        let not_array = || Error::Runtime(format!("{func}: {nth} argument is not an array"));
        if let Some(slot) = self.local_mut(name) {
            let v = match mem::replace(slot, Value::Uninit) {
                Value::Uninit => Value::Array(AwkArray::new()),
                a @ Value::Array(_) => a,
                scalar => {
                    *slot = scalar;
                    return Err(not_array());
                }
            };
            let hidden = format!("{FRAME_ARRAY_PREFIX}{name}");
            self.rt.vars.insert(hidden.clone(), v);
            return Ok(hidden);
        }
        let global_scalar = match self.cp.slot_map.get(name) {
            Some(&slot) => !matches!(self.rt.slots[slot as usize], Value::Uninit),
            None => !matches!(
                self.rt.get_global_var(name),
                None | Some(Value::Uninit | Value::Array(_))
            ),
        };
        if global_scalar {
            return Err(not_array());
        }
        if !matches!(self.rt.vars.get(name), Some(Value::Array(_))) {
            // Copies an array a parallel worker inherited, else creates one.
            self.root_array_mut(name)?;
        }
        Ok(name.to_string())
    }

    /// Undo [`Self::bind_array_arg`]: move a frame array back from its hidden
    /// global into the innermost frame. A no-op for a global target.
    fn unbind_array_arg(&mut self, name: &str, bound: &str) {
        if bound == name {
            return;
        }
        let v = self
            .rt
            .vars
            .remove(bound)
            .unwrap_or_else(|| Value::Array(AwkArray::new()));
        if let Some(slot) = self.local_mut(name) {
            *slot = v;
        }
    }

    /// [`Self::bind_array_arg`] for the target and optional separators array of
    /// `split` / `patsplit`, checked in gawk's order: the fourth argument
    /// first, then the second, then that they are not the same array.
    fn bind_split_arrays(
        &mut self,
        func: &str,
        arr: &str,
        seps: Option<&str>,
    ) -> Result<(String, Option<String>)> {
        let Some(seps) = seps else {
            return Ok((self.bind_array_arg(arr, func, "second")?, None));
        };
        let seps_bound = self.bind_array_arg(seps, func, "fourth")?;
        if seps == arr {
            return Err(Error::Runtime(format!(
                "{func}: cannot use the same array for second and fourth args"
            )));
        }
        let arr_bound = self.bind_array_arg(arr, func, "second")?;
        Ok((arr_bound, Some(seps_bound)))
    }

    fn symtab_has(&self, key: &str) -> bool {
        self.rt.array_has("SYMTAB", key)
    }

    fn symtab_key_count(&self) -> usize {
        self.rt.symtab_keys_reflect().len()
    }

    /// Keys for `for (k in …)` / `SYMTAB` iteration order, including **`PROCINFO["sorted_in"]`** and
    /// user-defined comparators (`cmp` with two index arguments).
    pub(crate) fn for_in_keys(&mut self, name: &str) -> Result<Vec<AwkStr>> {
        // POSIX array call-by-reference: check the current frame for an
        // array param with this name before falling through to global vars.
        // A parameter array honors `PROCINFO["sorted_in"]` exactly as a global
        // one does; its keys used to come back in hash order.
        let rt = &*self.rt;
        let frame_keys: Option<Vec<AwkStr>> = match self.local(name) {
            Some(Value::Array(a)) => Some(rt.for_in_keys_of(a)),
            _ => None,
        };

        if let SortedInMode::CustomFn(fname) = sorted_in_mode(self.rt) {
            if name == "SYMTAB" {
                let mut keys = self.rt.symtab_keys_reflect();
                if self.rt.posix {
                    return Ok(keys);
                }
                sort_keys_with_custom_cmp(self, &mut keys, fname.as_str(), name)?;
                return Ok(keys);
            }
            let mut keys = match frame_keys {
                Some(k) => k,
                None => {
                    let Some(Value::Array(a)) = self.rt.get_global_var(name) else {
                        return Ok(Vec::new());
                    };
                    a.keys()
                }
            };
            if self.rt.posix {
                return Ok(keys);
            }
            sort_keys_with_custom_cmp(self, &mut keys, fname.as_str(), name)?;
            return Ok(keys);
        }
        if let Some(keys) = frame_keys {
            return Ok(keys);
        }
        Ok(self.rt.array_keys(name))
    }

    fn symtab_delete(&mut self, key: &str) {
        if let Some(&slot) = self.cp.slot_map.get(key) {
            let i = slot as usize;
            if i < self.rt.slots.len() {
                self.rt.slots[i] = Value::Uninit;
            }
        }
        self.rt.vars.remove(key);
    }

    /// Run `f` with `str_ref(idx)` as `&str` without a heap allocation when the name is short.
    fn with_short_pool_name_mut<T>(&mut self, idx: u32, f: impl FnOnce(&mut Self, &str) -> T) -> T {
        let s = self.str_ref(idx);
        if s.len() <= POOL_NAME_STACK_MAX {
            let mut buf = [0u8; POOL_NAME_STACK_MAX];
            buf[..s.len()].copy_from_slice(s.as_bytes());
            let name = std::str::from_utf8(&buf[..s.len()])
                .expect("interned identifier must be valid UTF-8");
            f(self, name)
        } else {
            let owned = s.to_string();
            f(self, owned.as_str())
        }
    }

    fn set_var(&mut self, name: &str, val: Value) -> Result<()> {
        // gawk, mawk and one-true-awk all make a plain assignment fatal when
        // either side is a whole array: `y = x` after `x[1]=1` ("attempt to use
        // array `x' in a scalar context") and `arr = 5` after `split(…, arr)`
        // ("attempt to use array `arr' in a scalar context"). awkrs used to
        // accept both silently — the first aliased the array under a second
        // name, the second replaced it with a scalar — so a program that the
        // references reject with status 2 ran to completion here.
        //
        // `delete arr` does NOT undo array-ness in any reference, and the check
        // is deliberately placed here rather than at `Op::SetVar` so the
        // compound (`+=`), increment and `for (k in …)` loop-variable paths,
        // which all funnel through this one function, are covered too.
        val.reject_if_array_scalar()?;
        let bound_by_ref = self.locals.last().is_some_and(|f| !f.refs.is_empty());
        if bound_by_ref && matches!(self.local(name), Some(Value::Array(_))) {
            return Err(array_in_scalar_context(name));
        }
        if let Some(frame) = self.locals.last_mut() {
            if let Some(v) = frame.vars.get_mut(name) {
                if matches!(v, Value::Array(_)) {
                    return Err(array_in_scalar_context(name));
                }
                *v = val;
                // A parameter bound to an untyped variable of the caller is
                // the callee's own scalar from its first assignment on.
                frame.refs.retain(|(p, _)| p != name);
                return Ok(());
            }
        }
        if name == "NF" {
            let n = val.as_number() as i32;
            self.rt.set_nf(n)?;
            return Ok(());
        }
        // gawk parity: NR/FNR are user-assignable. The internal counters
        // (`rt.nr`/`rt.fnr`) are read directly by `Op::GetNR` / `Op::GetFNR`,
        // so updating `rt.vars` alone wouldn't propagate to subsequent reads.
        // Keep both in sync — the input loop adds 1 to `rt.nr` per record, so
        // a user-set value of N causes the next record to see N+1.
        if name == "NR" {
            self.rt.nr = val.as_number();
            return Ok(());
        }
        if name == "FNR" {
            self.rt.fnr = val.as_number();
            return Ok(());
        }
        // Check slots
        if let Some(&slot) = self.cp.slot_map.get(name) {
            self.rt.slots[slot as usize] = val;
            return Ok(());
        }
        // Update cached OFS/ORS bytes when those vars change.
        match name {
            "OFS" => self.rt.ofs_bytes = val.as_str().into_bytes(),
            "ORS" => self.rt.ors_bytes = val.as_str().into_bytes(),
            "FS" | "FPAT" => self.rt.note_split_var_assigned(name),
            "FIELDWIDTHS" => {
                crate::runtime::parse_fieldwidths(&val.as_str())?;
                self.rt.note_split_var_assigned(name);
            }
            // RS / CONVFMT: no cached bytes; next read uses [`Runtime::rs_string`] / CONVFMT lookup.
            _ => {}
        }
        // The global-target half of the array-in-scalar-context rule. It rides
        // on the lookup the store needs anyway, so it costs nothing extra; a
        // slot can never hold an array (the compiler keeps array-typed names
        // out of `slot_map`), which is why the slot path above skips it.
        match self.rt.vars.get_mut(name) {
            Some(Value::Array(_)) => return Err(array_in_scalar_context(name)),
            Some(v) => *v = val,
            None => {
                self.rt.vars.insert(name.to_string(), val);
            }
        }
        Ok(())
    }

    /// Resolve variable name from the string pool without a heap `String` when the
    /// identifier is short (see [`POOL_NAME_STACK_MAX`]), e.g. `for (k in a)`.
    fn set_var_interned(&mut self, var_idx: u32, val: Value) -> Result<()> {
        self.with_short_pool_name_mut(var_idx, |ctx, name| ctx.set_var(name, val))
    }

    #[inline]
    fn push(&mut self, v: Value) {
        self.stack.push(v);
    }

    #[inline]
    fn pop(&mut self) -> Value {
        self.stack.pop().unwrap_or(Value::Str(String::new().into()))
    }

    #[inline]
    fn peek(&self) -> &Value {
        self.stack.last().unwrap_or(&EMPTY_STR)
    }

    fn str_ref(&self, idx: u32) -> &str {
        self.cp.strings.get(idx)
    }

    /// `typeof(arr[key])`, frame-aware like every other element access: an
    /// array parameter or local array is looked up in the current frame, not
    /// among the globals. The subscript makes `arr` an array, as gawk's
    /// `Op_subscript` does — an untyped name is an (empty) array afterwards.
    /// gawk also creates the element itself in a state `typeof` still reports
    /// as `"untyped"`; awkrs has no value for that state and leaves the element
    /// absent, so `length(arr)` does not count it.
    fn typeof_array_elem(&mut self, name: &str, key: &str) -> &'static str {
        if let Some(slot) = self.local_mut(name) {
            if matches!(slot, Value::Uninit) {
                *slot = Value::Array(AwkArray::new());
            }
            return match slot {
                Value::Array(a) => builtins::awk_typeof_elem(a.get(key)),
                _ => "untyped",
            };
        }
        if matches!(self.rt.get_global_var(name), None | Some(Value::Uninit)) {
            self.rt
                .vars
                .insert(name.to_string(), Value::Array(AwkArray::new()));
        }
        builtins::awk_typeof_array_elem(self.rt, name, key)
    }

    /// `typeof(name)` for a simple identifier (mirrors lvalue resolution order).
    fn typeof_scalar_name(&self, name: &str) -> Value {
        match name {
            "NR" | "FNR" | "NF" => return Value::Str("number".into()),
            "FILENAME" => return Value::Str("string".into()),
            _ => {}
        }
        if let Some(v) = self.local(name) {
            return Value::StrLit(builtins::awk_typeof_value(v).into());
        }
        if let Some(&slot) = self.cp.slot_map.get(name) {
            let s = slot as usize;
            if matches!(self.rt.slots[s], Value::Uninit) && self.rt.slot_was_touched(s) {
                return Value::StrLit("unassigned".into());
            }
            return Value::StrLit(builtins::awk_typeof_value(&self.rt.slots[s]).into());
        }
        if let Some(v) = self.rt.get_global_var(name) {
            return Value::StrLit(builtins::awk_typeof_value(v).into());
        }
        Value::StrLit("untyped".into())
    }
}

/// gawk `split(s, a, " ", seps)`: with the default-whitespace separator the
/// leading whitespace goes in `seps[0]` and the trailing whitespace in
/// `seps[n]`, each only when there is some; a string of nothing but
/// whitespace yields no fields and lands whole in `seps[0]`.
fn set_default_split_edge_seps(rt: &mut Runtime, seps: &str, s: &[u8], n: usize) {
    let is_ws = |b: &u8| matches!(b, b' ' | b'\t' | b'\n');
    let lead = s.iter().take_while(|b| is_ws(b)).count();
    if lead > 0 {
        rt.array_set(seps, "0".into(), Value::Str(AwkStr::from(&s[..lead])));
    }
    let trail = s.iter().rev().take_while(|b| is_ws(b)).count();
    if n > 0 && trail > 0 {
        let tail = AwkStr::from(&s[s.len() - trail..]);
        rt.array_set(seps, n.to_string(), Value::Str(tail));
    }
}

/// gawk `asort(src [, dest [, how]])` (`by_value`) / `asorti(…)`: write the
/// array's values — or, for `asorti`, its indices — into `dest` (else `src`)
/// as `1..n` in sorted order, and return `n`.
fn exec_asort(
    ctx: &mut VmCtx<'_>,
    src: &str,
    dest: Option<&str>,
    how: Option<Value>,
    by_value: bool,
) -> Result<f64> {
    let fn_name = if by_value { "asort" } else { "asorti" };
    if src.is_empty() {
        return Err(Error::Runtime(format!(
            "0 is invalid as number of arguments for {fn_name}"
        )));
    }
    let mut pairs = ctx.array_pairs_for_sort(src, fn_name)?;
    order_sort_pairs(ctx, &mut pairs, how, by_value)?;
    let n = pairs.len() as f64;
    let reindexed: Vec<(String, Value)> = pairs
        .into_iter()
        .enumerate()
        .map(|(i, (k, v))| {
            // `asorti` stores indices, which are strings, never numeric strings.
            let out = if by_value { v } else { Value::StrLit(k) };
            (format!("{}", i + 1), out)
        })
        .collect();
    ctx.array_replace(dest.unwrap_or(src), reindexed);
    Ok(n)
}

/// Order `(index, value)` pairs for `asort` / `asorti`. A non-empty gawk `how`
/// is an `@ind_*` / `@val_*` token (the `PROCINFO["sorted_in"]` orderings) or
/// the name of a comparison function. Without one gawk sorts `asort` as
/// `@val_type_asc` (numbers, then strings, then subarrays, which are copied
/// to the destination like any other value) and `asorti` as `@ind_str_asc`;
/// string comparisons honor `IGNORECASE` either way.
fn order_sort_pairs(
    ctx: &mut VmCtx<'_>,
    pairs: &mut Vec<(AwkStr, Value)>,
    how: Option<Value>,
    by_value: bool,
) -> Result<()> {
    let how = how.map(|v| v.as_str()).filter(|s| !s.is_empty());
    let mode = match how {
        None if by_value => SortedInMode::ValTypeAsc,
        None => SortedInMode::IndStrAsc,
        Some(how) => match crate::runtime::parse_sorted_in_at_token(&how) {
            Some(mode) => mode,
            None => return sort_pairs_with_custom_cmp(ctx, pairs, &how),
        },
    };
    let mut arr = AwkArray::new();
    for (k, v) in pairs.drain(..) {
        arr.insert_bytes(k.as_bytes(), v);
    }
    let mut keys = arr.keys();
    crate::runtime::sort_for_in_keys(&mut keys, &arr, mode, ctx.rt.ignore_case_flag());
    pairs.extend(keys.into_iter().map(|k| {
        let v = arr.remove_bytes(k.as_bytes()).unwrap_or(Value::Uninit);
        (k, v)
    }));
    Ok(())
}

static EMPTY_STR: Value = Value::Str(AwkStr::new_const());

/// Turn the [`Error::Exit`] a user function raises for `exit` back into the
/// ordinary [`VmSignal::ExitPending`] that a top-level `exit` produces.
///
/// A function body runs in its own `execute` call, so its `exit` cannot return a
/// signal to the caller — the two `exec_call_user` implementations transport it
/// as `Error::Exit` instead. Left as an error it escapes the whole run, and the
/// driver skips `END`: `function f() { exit 4 } BEGIN { f() } END { print "end" }`
/// printed nothing where gawk, mawk and one-true-awk all print `end` and still
/// exit 4. Converting it back at the call boundary puts `exit` on the same path
/// whatever depth it was raised at. `next` and `nextfile` ride the same way
/// ([`Error::Next`], [`Error::NextFile`]): POSIX lets a function called from a
/// record rule end that rule. Every other error keeps propagating.
fn exit_signal_or(e: Error) -> Result<VmSignal> {
    match e {
        Error::Exit(_) => Ok(VmSignal::ExitPending),
        Error::Next => Ok(VmSignal::Next),
        Error::NextFile => Ok(VmSignal::NextFile),
        other => Err(other),
    }
}

// ── Signal from VM execution ────────────────────────────────────────────────

enum VmSignal {
    /// `Normal` variant.
    Normal,
    /// `Next` variant.
    Next,
    /// `NextFile` variant.
    NextFile,
    /// `Return` variant.
    Return(Value),
    /// `ExitPending` variant.
    ExitPending,
}

// ── Public API ──────────────────────────────────────────────────────────────
/// `vm_run_begin` — see implementation for the contract.
pub fn vm_run_begin(cp: &CompiledProgram, rt: &mut Runtime) -> Result<()> {
    let mut ctx = VmCtx::new(cp, rt);
    for chunk in &cp.begin_chunks {
        match execute(chunk, &mut ctx)? {
            VmSignal::Next => return Err(Error::Runtime("`next` is invalid in BEGIN".into())),
            VmSignal::NextFile => {
                return Err(Error::Runtime("`nextfile` is invalid in BEGIN".into()));
            }
            VmSignal::Return(_) => return Err(Error::Runtime("`return` outside function".into())),
            VmSignal::ExitPending => {
                ctx.recycle();
                return Ok(());
            }
            VmSignal::Normal => {}
        }
    }
    ctx.recycle();
    Ok(())
}
/// `vm_run_end` — see implementation for the contract.
pub fn vm_run_end(cp: &CompiledProgram, rt: &mut Runtime) -> Result<()> {
    let mut ctx = VmCtx::new(cp, rt);
    for chunk in &cp.end_chunks {
        match execute(chunk, &mut ctx)? {
            VmSignal::Next => return Err(Error::Runtime("`next` is invalid in END".into())),
            VmSignal::NextFile => {
                return Err(Error::Runtime("`nextfile` is invalid in END".into()));
            }
            VmSignal::Return(_) => return Err(Error::Runtime("`return` outside function".into())),
            VmSignal::ExitPending => {
                ctx.recycle();
                return Ok(());
            }
            VmSignal::Normal => {}
        }
    }
    ctx.recycle();
    Ok(())
}
/// Run the `BEGINFILE` rules for the input source about to be read. `true`
/// when one of them executed `nextfile`: as in gawk (`Op_K_nextfile` with
/// `currule == BEGINFILE`), the remaining `BEGINFILE` rules are skipped and the
/// caller skips the file — running `ENDFILE` for it only if it opened cleanly.
pub fn vm_run_beginfile(cp: &CompiledProgram, rt: &mut Runtime) -> Result<bool> {
    // gawk starts every input file with an empty record: in `BEGINFILE`, `$0`
    // is `""` and `NF` is 0, not the previous file's last record.
    if !cp.beginfile_chunks.is_empty() {
        rt.set_record_with_current_fs(b"");
    }
    let mut ctx = VmCtx::new(cp, rt);
    let mut skip_file = false;
    for chunk in &cp.beginfile_chunks {
        match execute(chunk, &mut ctx)? {
            VmSignal::Next => return Err(Error::Runtime("`next` is invalid in BEGINFILE".into())),
            VmSignal::NextFile => {
                skip_file = true;
                break;
            }
            VmSignal::Return(_) => return Err(Error::Runtime("`return` outside function".into())),
            VmSignal::ExitPending => break,
            VmSignal::Normal => {}
        }
    }
    ctx.recycle();
    Ok(skip_file)
}
/// `vm_run_endfile` — see implementation for the contract.
pub fn vm_run_endfile(cp: &CompiledProgram, rt: &mut Runtime) -> Result<()> {
    let mut ctx = VmCtx::new(cp, rt);
    for chunk in &cp.endfile_chunks {
        match execute(chunk, &mut ctx)? {
            VmSignal::Next => return Err(Error::Runtime("`next` is invalid in ENDFILE".into())),
            VmSignal::NextFile => {
                return Err(Error::Runtime("`nextfile` is invalid in ENDFILE".into()));
            }
            VmSignal::Return(_) => return Err(Error::Runtime("`return` outside function".into())),
            VmSignal::ExitPending => {
                ctx.recycle();
                return Ok(());
            }
            VmSignal::Normal => {}
        }
    }
    ctx.recycle();
    Ok(())
}

/// Evaluate a compiled pattern against the current record.
pub fn vm_pattern_matches(
    rule: &CompiledRule,
    cp: &CompiledProgram,
    rt: &mut Runtime,
) -> Result<bool> {
    match &rule.pattern {
        CompiledPattern::Always => Ok(true),
        CompiledPattern::Regexp(idx) => {
            let pat = cp.strings.get_blob(*idx);
            rt.ensure_regex_bytes(pat).map_err(Error::Runtime)?;
            Ok(rt.regex_ref_bytes(pat).is_match(rt.record.as_bytes()))
        }
        CompiledPattern::LiteralRegexp(idx) => {
            let pat = cp.strings.get_blob(*idx);
            // gawk parity: when `IGNORECASE` is set, the literal-regex fast
            // path must still match case-insensitively. Previously awkrs's
            // optimization bypassed regex compilation, so `IGNORECASE=1` had
            // no effect on bare `/abc/` patterns.
            if rt.ignore_case_flag() {
                rt.ensure_regex_bytes(pat).map_err(Error::Runtime)?;
                Ok(rt.regex_ref_bytes(pat).is_match(rt.record.as_bytes()))
            } else {
                Ok(rt.record.contains_bytes(pat))
            }
        }
        CompiledPattern::Expr(chunk) => {
            let mut ctx = VmCtx::new(cp, rt);
            let r = execute(chunk, &mut ctx)?;
            let val = truthy(&ctx.pop())?;
            // Drop VmSignal — Expr patterns can't produce Next/Exit
            let _ = r;
            ctx.recycle();
            Ok(val)
        }
        CompiledPattern::Range { .. } => Ok(false), // handled via [`vm_range_step`]
    }
}

/// Match one range-pattern endpoint (regex, expr, empty, `BEGIN`-style never, or nested-range error).
pub fn vm_match_range_endpoint(
    ep: &CompiledRangeEndpoint,
    cp: &CompiledProgram,
    rt: &mut Runtime,
) -> Result<bool> {
    match ep {
        CompiledRangeEndpoint::Always => Ok(true),
        CompiledRangeEndpoint::Never => Ok(false),
        CompiledRangeEndpoint::NestedRangeError => {
            Err(Error::Runtime("nested range pattern".into()))
        }
        CompiledRangeEndpoint::Regexp(idx) => {
            let pat = cp.strings.get_blob(*idx);
            rt.ensure_regex_bytes(pat).map_err(Error::Runtime)?;
            Ok(rt.regex_ref_bytes(pat).is_match(rt.record.as_bytes()))
        }
        CompiledRangeEndpoint::LiteralRegexp(idx) => {
            let pat = cp.strings.get_blob(*idx);
            if rt.ignore_case_flag() {
                rt.ensure_regex_bytes(pat).map_err(Error::Runtime)?;
                Ok(rt.regex_ref_bytes(pat).is_match(rt.record.as_bytes()))
            } else {
                Ok(rt.record.contains_bytes(pat))
            }
        }
        CompiledRangeEndpoint::Expr(chunk) => {
            let mut ctx = VmCtx::new(cp, rt);
            let r = execute(chunk, &mut ctx)?;
            let val = truthy(&ctx.pop())?;
            let _ = r;
            ctx.recycle();
            Ok(val)
        }
    }
}

/// Range pattern: `state` is false until `start` matches, then true until `end` matches after a run.
pub fn vm_range_step(
    state: &mut bool,
    start: &CompiledRangeEndpoint,
    end: &CompiledRangeEndpoint,
    cp: &CompiledProgram,
    rt: &mut Runtime,
) -> Result<bool> {
    if !*state && vm_match_range_endpoint(start, cp, rt)? {
        *state = true;
    }
    if *state {
        let run = true;
        if vm_match_range_endpoint(end, cp, rt)? {
            *state = false;
        }
        return Ok(run);
    }
    Ok(false)
}

/// Execute a rule body; maps the VM completion status to [`Flow`] for the record loop driver.
pub fn vm_run_rule(
    rule: &CompiledRule,
    cp: &CompiledProgram,
    rt: &mut Runtime,
    print_out: Option<&mut Vec<String>>,
    profile_record_idx: Option<usize>,
) -> Result<Flow> {
    if let Some(i) = profile_record_idx {
        if i < rt.profile_record_hits.len() {
            rt.profile_record_hits[i] = rt.profile_record_hits[i].saturating_add(1);
        }
    }
    let mut ctx = match print_out {
        Some(buf) => VmCtx::with_print_capture(cp, rt, buf),
        None => VmCtx::new(cp, rt),
    };
    let result = match execute(&rule.body, &mut ctx)? {
        VmSignal::Normal => Ok(Flow::Normal),
        VmSignal::Next => Ok(Flow::Next),
        VmSignal::NextFile => Ok(Flow::NextFile),
        VmSignal::Return(_) => Err(Error::Runtime(
            "`return` used outside function in rule action".into(),
        )),
        VmSignal::ExitPending => Ok(Flow::ExitPending),
    };
    ctx.recycle();
    result
}

// ── fusevm dispatch (shared VM + JIT) ──────────────────────────────────────

/// Seed a freshly-constructed fusevm VM's base-frame slots from awkrs runtime
/// slot values (coerced to `f64`). Slots flow in as *data* rather than baked
/// `LoadFloat` constants so the translated chunk's `op_hash` is stable across
/// records — a prerequisite for fusevm's op_hash-keyed block-JIT warmup and
/// persistent on-disk native cache to engage.
/// Walk a built fusevm chunk and collect the sorted-unique set of slot
/// indices it WRITES to via `fusevm::Op::SetSlot`. Computed once per chunk
/// at cache time so the per-record writeback only iterates the modified
/// slots instead of walking 0..N runtime slots. Awkrs's bridge translates
/// every slot-write (assign, compound-assign, incr/decr) into a sequence
/// ending in `SetSlot`, so this scan captures the full write set.
fn compute_written_slots(chunk: &fusevm::Chunk) -> Vec<u16> {
    let mut v: Vec<u16> = chunk
        .ops
        .iter()
        .filter_map(|op| match op {
            fusevm::Op::SetSlot(idx) => Some(*idx),
            _ => None,
        })
        .collect();
    v.sort_unstable();
    v.dedup();
    v
}

/// Direct-iter seed from awkrs runtime slots — no intermediate `Vec<f64>`
/// allocation. Per-record hot path: `try_fusevm_dispatch` /
/// `run_fusevm_region` call this every record. (A narrow-read-slots version
/// was tried but regressed: for typical awkrs slot counts of 3-5, the
/// per-iteration bounds check on `slots.get(idx)` costs more than the
/// saved `set_slot` calls. The flat-iter version has no bounds check and
/// wins for small N.)
fn seed_fusevm_slots_from_runtime(vm: &mut fusevm::VM, slots: &[Value]) {
    for (i, slot) in slots.iter().enumerate() {
        vm.set_slot(i as u16, fusevm::Value::Float(slot.as_number()));
    }
}

thread_local! {
    /// Pointer to the awkrs [`Runtime`] currently executing a fusevm chunk on
    /// this thread, used by [`awkrs_fusevm_field_num_hook`] to satisfy
    /// `$N` numeric reads inside JIT-compiled chunks. Set by
    /// [`FieldHookGuard::new`] before `vm.run()` and cleared on drop, so the
    /// hook only sees a live runtime during a real dispatch.
    static AWKRS_RT_PTR: std::cell::Cell<*mut Runtime> =
        const { std::cell::Cell::new(std::ptr::null_mut()) };
}

/// Hook installed in fusevm (via [`fusevm::set_awk_field_num_hook`]) so the
/// JIT-compiled `fusevm::Op::AwkGetFieldNum` can read the active awk record's
/// `$idx` field as a number. Reads `AWKRS_RT_PTR` for the active runtime;
/// returns `0.0` when no dispatch is in flight (matches awk's missing-field
/// coercion) or when the underlying `field_as_number` call errors (only
/// possible on `idx < 0`, which the bytecode emitter never produces).
extern "C" fn awkrs_fusevm_field_num_hook(idx: i64) -> f64 {
    let ptr = AWKRS_RT_PTR.with(|c| c.get());
    if ptr.is_null() {
        return 0.0;
    }
    // SAFETY: AWKRS_RT_PTR is non-null only between FieldHookGuard::new and its
    // Drop. The guard is constructed from `&mut Runtime` and outlives every
    // hook call that fires inside `vm.run()`. fusevm calls the hook only on
    // the same thread that ran `set_awk_field_num_hook`, so there's no
    // cross-thread aliasing.
    let rt = unsafe { &mut *ptr };
    rt.field_as_number(idx as i32).unwrap_or(0.0)
}

/// RAII guard: install the fusevm field-num hook and stash the active Runtime
/// pointer for the duration of a chunk dispatch. Restoration happens on drop,
/// so panics during `vm.run()` still tear the TLS down cleanly. Reentrant
/// (nested dispatches save and restore the previous pointer).
struct FieldHookGuard {
    prev_ptr: *mut Runtime,
}

impl FieldHookGuard {
    fn new(rt: &mut Runtime) -> Self {
        let new_ptr: *mut Runtime = rt as *mut _;
        let prev_ptr = AWKRS_RT_PTR.with(|c| c.replace(new_ptr));
        // Re-install on every call (cheap) so a host that toggles the hook
        // between dispatches doesn't observe a stale binding.
        fusevm::set_awk_field_num_hook(Some(awkrs_fusevm_field_num_hook));
        Self { prev_ptr }
    }
}

impl Drop for FieldHookGuard {
    fn drop(&mut self) {
        AWKRS_RT_PTR.with(|c| c.set(self.prev_ptr));
        if self.prev_ptr.is_null() {
            fusevm::set_awk_field_num_hook(None);
        }
    }
}

/// Translate an awkrs chunk to a fusevm chunk and execute via fusevm's VM.
/// Eligibility + the op→fusevm translation live in
/// `fusevm_bridge::build_numeric_chunk` (the single source of truth); this
/// wrapper marshals awkrs slot values in, runs, and writes modified slots back.
fn try_fusevm_dispatch(chunk: &Chunk, ctx: &mut VmCtx<'_>) -> Result<Option<VmSignal>> {
    let ops = &chunk.ops;
    let cp = ctx.cp;
    let slot_count = ctx.rt.slots.len();

    // Per-(chunk pointer, bignum) cache for the built fusevm::Chunk. The
    // translation is identical across every dispatch on the same awkrs Chunk
    // (chunks are immutable for the program's lifetime); caching skips the
    // eligibility check + 2-pass op→fusevm translation that
    // build_numeric_chunk would otherwise repeat per record. `Some(None)` =
    // checked-and-not-eligible (short-circuit). bignum is in the key because
    // it affects eligibility (numeric ops on Mpfr aren't lowered).
    let cache_key = (chunk as *const Chunk as usize, ctx.rt.bignum);
    // Side-table fast path: 99%+ of dispatches in a tight record loop hit
    // the last-seen chunk. One tuple compare + Arc::clone, no HashMap.
    let cached_arc: Option<std::sync::Arc<(fusevm::Chunk, Vec<u16>)>> =
        if cache_key == ctx.rt.fuse_last_chunk_key {
            ctx.rt.fuse_last_chunk_value.clone()
        } else {
            // HashMap fallback. Also populate / update the side cache so
            // subsequent dispatches of THIS chunk skip the HashMap.
            let entry = match ctx.rt.fuse_chunk_cache.get(&cache_key) {
                Some(v) => v.clone(),
                None => {
                    let built = crate::fusevm_bridge::build_numeric_chunk(
                        ops,
                        ctx.rt.bignum,
                        |idx| cp.strings.get(idx).parse::<f64>().unwrap_or(0.0),
                        |idx| cp.strings.get(idx),
                    );
                    let cache_entry = built.map(|c| {
                        let w = compute_written_slots(&c);
                        std::sync::Arc::new((c, w))
                    });
                    ctx.rt
                        .fuse_chunk_cache
                        .insert(cache_key, cache_entry.clone());
                    cache_entry
                }
            };
            ctx.rt.fuse_last_chunk_key = cache_key;
            ctx.rt.fuse_last_chunk_value = entry.clone();
            entry
        };
    let (fuse_chunk, written_slots) = match cached_arc {
        Some(arc) => (arc.0.clone(), arc.1.clone()),
        None => return Ok(None),
    };

    // Execute via fusevm VM. Enable the tracing JIT so fusevm's Cranelift
    // tiers engage: block JIT for fully-eligible chunks (whole chunk → native,
    // warmed across records via fusevm's op_hash-keyed TLS cache) and the
    // tracing JIT for hot in-chunk loops (e.g. BEGIN/END counted loops). Both
    // tiers round-trip awk's f64 slots via fusevm's SlotKind bit-pattern model;
    // cold/one-shot chunks fall through to the interpreter at zero extra cost.
    // Acquire a recycled VM from the pool (or allocate a fresh one if the
    // pool is empty). `VM::reset(chunk)` preserves Vec capacities (stack,
    // frames, slot_buf, …) so subsequent records reuse the underlying
    // allocations. For an awk one-liner over millions of records this skips
    // per-record VM allocation of the VM's stack/frame/global storage.
    let mut vm = ctx.rt.fuse_vm_pool.acquire(fuse_chunk);
    // Seed only the slots the chunk READS (precomputed once at cache time).
    // For `{ sum += $1 }` that's 1 slot (sum) instead of all N runtime slots
    // (NR/NF/FS/sum/…). Cuts per-record seeding work proportionally.
    seed_fusevm_slots_from_runtime(&mut vm, &ctx.rt.slots);
    vm.enable_tracing_jit();
    // Install the field-num hook for the duration of vm.run(). Chunks that
    // never emit AwkGetFieldNum pay only the (cheap) TLS write.
    let _hook_guard = FieldHookGuard::new(ctx.rt);
    let result = vm.run();
    drop(_hook_guard);

    // Write back only the slots the chunk actually MODIFIES (precomputed
    // once at cache time from the chunk's `Op::SetSlot` instances — see
    // `compute_written_slots`). Old loop walked 0..slot_count on every
    // record; for an awk program like `{ sum += $1 }` only one slot is
    // written, so this drops O(N) writeback work to O(K) where K is
    // typically 1-3 even for moderately complex programs.
    if let Some(frame) = vm.frames.last() {
        let max_idx = frame.slots.len().min(slot_count);
        for &slot_idx in &written_slots {
            let idx = slot_idx as usize;
            if idx >= max_idx {
                continue;
            }
            match &frame.slots[idx] {
                fusevm::Value::Float(f) => ctx.rt.slots[idx] = Value::Num(*f),
                fusevm::Value::Int(n) => ctx.rt.slots[idx] = Value::Num(*n as f64),
                _ => {}
            }
        }
    }
    // Also check if the frame was already popped (VM ran to completion)
    // — slots were in the last frame which may have been consumed
    if vm.frames.is_empty() && slot_count > 0 {
        // Frame was consumed by PopFrame or end-of-execution.
        // The VM doesn't auto-pop PushFrame at end, so slots should still be there.
        // If not, the original values are unchanged (no writeback needed).
    }

    // Map fusevm result back to awkrs stack + signal.
    // VM::run() pops the last stack value into VMResult::Ok(val), so push it
    // onto ctx.stack so callers that inspect the stack (e.g. pattern truthiness)
    // see the result.
    let signal = match result {
        fusevm::VMResult::Ok(ref val) => {
            match val {
                fusevm::Value::Float(f) => ctx.push(Value::Num(*f)),
                fusevm::Value::Int(n) => ctx.push(Value::Num(*n as f64)),
                fusevm::Value::Bool(b) => ctx.push(Value::Num(if *b { 1.0 } else { 0.0 })),
                _ => ctx.push(Value::Num(0.0)),
            }
            // Also push any remaining stack values (multi-value results)
            for val in &vm.stack {
                match val {
                    fusevm::Value::Float(f) => ctx.push(Value::Num(*f)),
                    fusevm::Value::Int(n) => ctx.push(Value::Num(*n as f64)),
                    fusevm::Value::Bool(b) => ctx.push(Value::Num(if *b { 1.0 } else { 0.0 })),
                    _ => ctx.push(Value::Num(0.0)),
                }
            }
            Ok(Some(VmSignal::Normal))
        }
        fusevm::VMResult::Halted => {
            // No result value — rule body with side effects only
            Ok(Some(VmSignal::Normal))
        }
        fusevm::VMResult::Error(msg) => Err(Error::Runtime(msg)),
    };
    // Return the VM to the pool — allocations preserved for the next record.
    ctx.rt.fuse_vm_pool.release(vm);
    signal
}

/// Run an eligible numeric *prefix region* (`ops`, identified by
/// [`fusevm_bridge::eligible_loop_prefix`]) on fusevm with the tracing JIT
/// enabled, then write the resulting slot values back into the awkrs runtime.
/// Unlike [`try_fusevm_dispatch`] this leaves nothing on the awkrs stack — the
/// region is stack-neutral by construction — so the awkrs interpreter resumes
/// cleanly at the op following the region.
fn run_fusevm_region(ops: &[Op], ctx: &mut VmCtx<'_>) -> Result<bool> {
    let cp = ctx.cp;
    let slot_count = ctx.rt.slots.len();

    // Per-(slice base, slice len, bignum) cache. The slice is &chunk.ops[..k]
    // where k is determined by `eligible_loop_prefix` on the same chunk —
    // same chunk → same k → same (ptr, len). Caching skips repeated
    // build_numeric_chunk work per record. See `Runtime::fuse_prefix_chunk_cache`.
    let cache_key = (ops.as_ptr() as usize, ops.len(), ctx.rt.bignum);
    let cached_arc: Option<std::sync::Arc<(fusevm::Chunk, Vec<u16>)>> =
        match ctx.rt.fuse_prefix_chunk_cache.get(&cache_key) {
            Some(v) => v.clone(),
            None => {
                let built = crate::fusevm_bridge::build_numeric_chunk(
                    ops,
                    ctx.rt.bignum,
                    |idx| cp.strings.get(idx).parse::<f64>().unwrap_or(0.0),
                    |idx| cp.strings.get(idx),
                );
                let cache_entry = built.map(|c| {
                    let w = compute_written_slots(&c);
                    std::sync::Arc::new((c, w))
                });
                ctx.rt
                    .fuse_prefix_chunk_cache
                    .insert(cache_key, cache_entry.clone());
                cache_entry
            }
        };
    let (fuse_chunk, written_slots) = match cached_arc {
        Some(arc) => (arc.0.clone(), arc.1.clone()),
        // The region couldn't be lowered. Report "didn't run" so the
        // caller falls back to the interpreter. (Should be
        // unreachable while `eligible_loop_prefix`'s `stack_delta`
        // stays a subset of `is_fusevm_eligible`.)
        None => return Ok(false),
    };

    // Pool-acquired VM (see `try_fusevm_dispatch` for the rationale).
    let mut vm = ctx.rt.fuse_vm_pool.acquire(fuse_chunk);
    seed_fusevm_slots_from_runtime(&mut vm, &ctx.rt.slots);
    vm.enable_tracing_jit();
    // This region is always a hot loop (`eligible_loop_prefix` requires a
    // backward jump) but the offloaded chunk runs `vm.run()` exactly once, so
    // the block JIT's default warmup threshold (compile on the 2nd invocation)
    // would never trip — the loop would run on fusevm's *interpreter*, which is
    // slower than awkrs's own. Force eager block compilation (threshold 0) for
    // the duration of this run so the loop JIT-compiles on its single
    // invocation, then restore the prior thread config. Measured: a 30M-iter
    // numeric loop drops from ~21s (interpreter offload) / ~11s (awkrs
    // interpreter) to ~0.1s (eager native).
    let jit = fusevm::JitCompiler::new();
    let saved_cfg = jit.get_config();
    let mut eager_cfg = saved_cfg;
    eager_cfg.block_threshold = 0;
    jit.set_config(eager_cfg);
    // Install the field-num hook for the duration of vm.run() (same as
    // `try_fusevm_dispatch`).
    let _hook_guard = FieldHookGuard::new(ctx.rt);
    let result = vm.run();
    drop(_hook_guard);
    jit.set_config(saved_cfg);
    if let fusevm::VMResult::Error(msg) = result {
        ctx.rt.fuse_vm_pool.release(vm);
        return Err(Error::Runtime(msg));
    }

    if let Some(frame) = vm.frames.last() {
        let max_idx = frame.slots.len().min(slot_count);
        for &slot_idx in &written_slots {
            let idx = slot_idx as usize;
            if idx >= max_idx {
                continue;
            }
            match &frame.slots[idx] {
                fusevm::Value::Float(f) => ctx.rt.slots[idx] = Value::Num(*f),
                fusevm::Value::Int(n) => ctx.rt.slots[idx] = Value::Num(*n as f64),
                _ => {}
            }
        }
    }
    ctx.rt.fuse_vm_pool.release(vm);
    Ok(true)
}

// ── Core VM loop ────────────────────────────────────────────────────────────

/// Whether fusevm dispatch is enabled. **On by default**; set `AWKRS_FUSEVM=0`
/// to force the awkrs interpreter.
///
/// Eligible chunks (`is_fusevm_eligible`) are pure-numeric and semantically
/// identical on fusevm's shared VM, so routing them through fusevm's executor +
/// persistent JIT cache is safe by default. Division/modulo stay eligible: the
/// bridge lowers them to the awk-specific `fusevm::Op::AwkDiv`/`AwkMod`, which
/// raise awkrs's fatal "division by zero attempted" error on a zero divisor
/// (POSIX awk) — distinct from fusevm's shared `Op::Div`/`Op::Mod` (used by
/// zshrs/stryke shell arithmetic), which yield `Undef`/`0`. So a divide-by-zero
/// surfaces faithfully on the fusevm path. `AWKRS_JIT=0` / `--no-optimize` still
/// force the interpreter regardless. Read once and cached to keep `execute()`
/// (per-record hot path) allocation- and syscall-free.
fn fusevm_dispatch_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("AWKRS_FUSEVM")
            .map(|v| v != "0")
            .unwrap_or(true)
    })
}

/// Run `chunk` (a rule action or a function body).
///
/// A `for (k in a)` loop left by `return`, `next`, `exit` or an error never
/// reaches its `ForInEnd`, so its iterator is dropped here. Left on the stack it
/// became the innermost iterator of the *caller*: a function that returned from
/// inside a `for (k in …)` made the caller's own `for (k in …)` step through
/// the function's keys from then on.
fn execute(chunk: &Chunk, ctx: &mut VmCtx<'_>) -> Result<VmSignal> {
    let iter_base = ctx.for_in_iters.len();
    let r = execute_chunk(chunk, ctx);
    ctx.for_in_iters.truncate(iter_base);
    r
}

fn execute_chunk(chunk: &Chunk, ctx: &mut VmCtx<'_>) -> Result<VmSignal> {
    let ops = &chunk.ops;
    let mut pc: usize = 0;
    // Tier 1: optionally offload eligible numeric chunks to fusevm's shared VM.
    // Gated by `jit_enabled` (`--no-optimize` / `AWKRS_JIT=0` force the awkrs
    // interpreter) AND `fusevm_dispatch_enabled()` (on by default; `AWKRS_FUSEVM=0`
    // forces the interpreter).
    if ctx.rt.jit_enabled && fusevm_dispatch_enabled() {
        match try_fusevm_dispatch(chunk, ctx) {
            Ok(Some(signal)) => return Ok(signal),
            Ok(None) => {
                // Whole chunk wasn't eligible (e.g. a trailing `print`); offload
                // just the eligible numeric loop prefix to fusevm's JIT, then
                // resume the interpreter at the first non-numeric op.
                if let Some(k) =
                    crate::fusevm_bridge::eligible_loop_prefix(ops, ctx.rt.bignum, |idx| {
                        ctx.cp.strings.get(idx)
                    })
                {
                    if run_fusevm_region(&ops[..k], ctx)? {
                        pc = k;
                    }
                }
            }
            Err(e) => return Err(e),
        }
    }
    let len = ops.len();

    while pc < len {
        match ops[pc] {
            // ── Constants ───────────────────────────────────────────────
            Op::PushNum(n) => {
                if ctx.rt.bignum {
                    ctx.push(Value::Mpfr(crate::bignum::literal_f64_to_mpfr(n, ctx.rt)));
                } else {
                    ctx.push(Value::Num(n));
                }
            }
            Op::PushNumDecimalStr(idx) => {
                let s = ctx.str_ref(idx);
                if ctx.rt.bignum {
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let f = crate::bignum::numeric_string_to_mpfr(s, prec, round);
                    ctx.push(Value::Mpfr(f));
                } else {
                    let i = idx as usize;
                    if ctx.rt.decimal_lits.len() <= i {
                        // One pass over the pool, once per run: a literal's
                        // value cannot change, so parsing it per execution was
                        // pure repetition.
                        ctx.rt.decimal_lits = ctx
                            .cp
                            .strings
                            .all()
                            .iter()
                            .map(|t| t.parse().unwrap_or(0.0))
                            .collect();
                    }
                    ctx.push(Value::Num(ctx.rt.decimal_lits[i]));
                }
            }
            Op::PushStr(idx) => ctx.push(Value::StrLit(ctx.str_ref(idx).to_string().into())),
            Op::PushStrBytes(idx) => {
                let b = ctx.cp.strings.get_blob(idx);
                ctx.push(Value::StrLit(AwkStr::from(b)));
            }
            Op::PushRegexp(idx) => {
                let b = ctx.cp.strings.get_blob(idx);
                ctx.push(Value::Regexp(AwkStr::from(b)));
            }

            // ── Variable access ─────────────────────────────────────────
            Op::GetVar(idx) => {
                let name = ctx.str_ref(idx).to_string();
                let v = ctx.get_var(name.as_str());
                ctx.push(v);
            }
            Op::GetVarArg(idx) => {
                let name = ctx.str_ref(idx).to_string();
                let v = match ctx.var_value_cow(&name) {
                    Cow::Borrowed(Value::Array(_)) => Value::Uninit,
                    v => v.into_owned(),
                };
                ctx.push(v);
            }
            Op::SetVar(idx) => {
                let val = ctx.peek().clone();
                ctx.set_var_interned(idx, val)?;
            }
            Op::GetSlot(slot) => {
                let v = match &ctx.rt.slots[slot as usize] {
                    Value::Num(n) => Value::Num(*n),
                    other => other.clone(),
                };
                ctx.rt.touch_slot(slot as usize);
                ctx.push(v);
            }
            Op::SetSlot(slot) => {
                // `y = x` with an array on the right compiles to
                // `GetVar(x); SetSlot(y)` — `y` is scalar-only so it got a slot
                // while the array-typed `x` did not. Without this the array was
                // aliased into a scalar slot instead of being rejected the way
                // every reference awk rejects it.
                ctx.peek().reject_if_array_scalar()?;
                ctx.rt.slots[slot as usize] = ctx.peek().clone();
                ctx.rt.touch_slot(slot as usize);
            }
            Op::GetField => {
                let i = ctx.pop().as_number() as i32;
                let v = ctx.rt.field(i)?;
                ctx.push(v);
            }
            Op::SetField => {
                let val = ctx.pop();
                let idx = ctx.pop().as_number() as i32;
                // gawk parity: assigning a number to `$n` stringifies via
                // CONVFMT (so `CONVFMT="%.2f"; $1=3.14159` stores `"3.14"`),
                // not via the f64 Display default which keeps full precision.
                // Bytes, not a rendering: `$1 = substr($0, 2, 1)` of a byte
                // that is not part of valid UTF-8 has to store that byte.
                let s = match &val {
                    Value::Num(n) => ctx.rt.num_to_string_convfmt(*n).into_bytes(),
                    Value::Mpfr(f) => ctx.rt.mpfr_to_string_convfmt(f).into_bytes(),
                    _ => val.as_bytes_cow().into_owned(),
                };
                // The assigned value's own type decides whether the field is a
                // POSIX numeric string: `$1 = $2` and `$1 = 42` stay numeric,
                // `$1 = "42"` and every computed string (`substr`, concatenation,
                // `sprintf`, …) do not — those already arrive as `StrLit`.
                let strnum = !matches!(&val, Value::StrLit(_) | Value::Regexp(_));
                ctx.rt.set_field_strnum(idx, &s, strnum)?;
                ctx.push(val);
            }
            Op::GetArrayElem(arr) => {
                let key_val = ctx.pop();
                let name = ctx.cp.strings.get(arr);
                // gawk parity: reading `x[k]` where `x` is a scalar is a fatal
                // "attempt to use scalar `x' as an array". POSIX auto-creates
                // arrays from missing names; we only error on existing non-array,
                // non-uninit values.
                check_array_target(ctx, name)?;
                // POSIX: reading `a[k]` auto-creates the entry as `Uninit` if
                // missing. Subsequent `k in a` returns 1, `typeof(a[k])` is
                // "untyped" (rather than "string" from a coerced "").
                //
                // An integer subscript reaches the array's integer half
                // directly, rendering no key for the array to parse back. An
                // array reached through a function parameter lives in a frame,
                // so that case keeps the frame-aware path, and a string
                // subscript borrows rather than allocating.
                let v = match crate::runtime::Runtime::subscript_int(&key_val) {
                    Some(i) if ctx.locals.is_empty() => ctx.rt.array_get_vivify_int(name, i),
                    _ => {
                        let mut kbuf = crate::runtime::KeyBuf::new();
                        let k = ctx.rt.array_key_bytes_in(&key_val, &mut kbuf);
                        ctx.array_elem_get_vivify_bytes(name, &k)
                    }
                };
                // gawk arrays of arrays: an element holding a subarray cannot
                // be read as a scalar.
                if matches!(v, Value::Array(_)) {
                    return Err(vm_subarray::subarray_read_fatal(ctx, name, &key_val));
                }
                ctx.push(v);
            }
            Op::SymtabKeyCount => {
                let n = ctx.symtab_key_count() as f64;
                ctx.push(Value::Num(n));
            }
            Op::TypeofVar(idx) => {
                let name = ctx.str_ref(idx);
                let t = ctx.typeof_scalar_name(name);
                ctx.push(t);
            }
            Op::TypeofSlot(slot) => {
                if ctx.rt.posix || ctx.rt.traditional {
                    return Err(Error::Runtime(
                        "`typeof` is a gawk extension not available in POSIX/traditional mode"
                            .into(),
                    ));
                }
                let t = if matches!(ctx.rt.slots[slot as usize], Value::Uninit)
                    && ctx.rt.slot_was_touched(slot as usize)
                {
                    "unassigned"
                } else {
                    builtins::awk_typeof_value(&ctx.rt.slots[slot as usize])
                };
                ctx.push(Value::StrLit(t.into()));
            }
            Op::TypeofArrayElem(arr) => {
                if ctx.rt.posix || ctx.rt.traditional {
                    return Err(Error::Runtime(
                        "`typeof` is a gawk extension not available in POSIX/traditional mode"
                            .into(),
                    ));
                }
                let key_val = ctx.pop();
                // POSIX: numeric subscripts are stringified via CONVFMT — the
                // same conversion `Op::SetArrayElem` used to store the entry.
                let k = ctx.rt.value_to_array_key(&key_val);
                let name = ctx.str_ref(arr);
                let t = if name == "SYMTAB" {
                    ctx.typeof_scalar_name(&k)
                } else {
                    let name = name.to_string();
                    check_array_target(ctx, &name)?;
                    Value::StrLit(ctx.typeof_array_elem(&name, &k).into())
                };
                ctx.push(t);
            }
            Op::TypeofField => {
                if ctx.rt.posix || ctx.rt.traditional {
                    return Err(Error::Runtime(
                        "`typeof` is a gawk extension not available in POSIX/traditional mode"
                            .into(),
                    ));
                }
                let i = ctx.pop().as_number() as i32;
                if i < 0 {
                    return Err(Error::Runtime("attempt to access field number -1".into()));
                }
                // gawk parity: fields are "strnum" if their string value parses
                // as a number (`$1` of "  42 " is "strnum"), "string" otherwise,
                // and "unassigned" when the field index is beyond NF.
                //
                // `$0` is its own case: it is "unassigned" only until the record
                // is first given a value. `BEGIN { print typeof($0) }` is
                // "unassigned" in gawk, and stays that way through a bare *read*
                // (`x = $0 ""`); reading a record, `getline`, or assigning `$0` /
                // `$n` / `NF` makes it "string".
                let unassigned_record = i == 0 && !ctx.rt.record_assigned;
                let t = if unassigned_record || ctx.rt.field_is_unassigned(i) {
                    "unassigned"
                } else {
                    let v = ctx.rt.field(i)?;
                    if v.is_numeric_str() && !matches!(&v, Value::Str(s) if s.is_empty()) {
                        "strnum"
                    } else {
                        "string"
                    }
                };
                ctx.push(Value::StrLit(t.into()));
            }
            Op::TypeofValue => {
                if ctx.rt.posix || ctx.rt.traditional {
                    return Err(Error::Runtime(
                        "`typeof` is a gawk extension not available in POSIX/traditional mode"
                            .into(),
                    ));
                }
                let v = ctx.pop();
                let t = builtins::awk_typeof_value(&v);
                ctx.push(Value::StrLit(t.into()));
            }
            Op::SetArrayElem(arr) => {
                let val = ctx.pop();
                // POSIX: numeric subscripts are stringified via CONVFMT.
                let key_val = ctx.pop();
                let name = ctx.cp.strings.get(arr);
                // gawk parity: `x[k] = …` on a scalar `x` is a fatal "attempt
                // to use scalar `x' as an array". Check both the local frames
                // and globals before delegating to `array_elem_set` (which
                // would silently overwrite a scalar with an array).
                check_array_target(ctx, name)?;
                // As in `Op::GetArrayElem`: an integer subscript stores through
                // the array's integer half, building no key. An array reached
                // through a function parameter lives in a frame, so that case
                // keeps the frame-aware path.
                let replaced = match crate::runtime::Runtime::subscript_int(&key_val) {
                    Some(i) if ctx.locals.is_empty() => ctx.rt.array_set_int(name, i, val.clone()),
                    _ => {
                        // Borrowed: the key text is already inside `key_val`
                        // (a field, a `getline` target, a `split` element), and
                        // an integer-looking subscript needs no owned key at
                        // all. `value_to_array_key` allocated one per store and
                        // the integer half of the array then dropped it.
                        let mut kbuf = crate::runtime::KeyBuf::new();
                        let key = ctx.rt.array_key_bytes_in(&key_val, &mut kbuf);
                        ctx.array_elem_set_bytes(name, key.as_ref(), val.clone())
                    }
                };
                // gawk arrays of arrays: a subarray cannot be overwritten by a
                // scalar. The check rides on the value the store replaced, so
                // an ordinary store pays nothing for it; the rare failure puts
                // the subarray back before raising the fatal.
                if let Some(Value::Array(sub)) = replaced {
                    return Err(vm_subarray::subarray_overwrite_fatal(
                        ctx, name, &key_val, sub,
                    ));
                }
                ctx.push(val);
            }

            // ── Compound assignment ─────────────────────────────────────
            Op::CompoundAssignVar(idx, bop) => {
                let rhs = ctx.pop();
                let new_val = ctx.with_short_pool_name_mut(
                    idx,
                    |ctx, name| -> crate::error::Result<Value> {
                        let old = match ctx.var_value_cow(name) {
                            Cow::Borrowed(v) => v.clone(),
                            Cow::Owned(v) => v,
                        };
                        let new_val = apply_binop(bop, &old, &rhs, ctx.rt.bignum, ctx.rt)?;
                        ctx.set_var(name, new_val.clone())?;
                        Ok(new_val)
                    },
                )?;
                ctx.push(new_val);
            }
            Op::CompoundAssignSlot(slot, bop) => {
                let rhs = ctx.pop();
                let new_val = apply_binop(
                    bop,
                    &ctx.rt.slots[slot as usize],
                    &rhs,
                    ctx.rt.bignum,
                    ctx.rt,
                )?;
                ctx.rt.slots[slot as usize] = new_val.clone();
                ctx.push(new_val);
            }
            Op::CompoundAssignField(bop) => {
                let rhs = ctx.pop();
                let idx = ctx.pop().as_number() as i32;
                let old = ctx.rt.field(idx)?;
                let new_val = apply_binop(bop, &old, &rhs, ctx.rt.bignum, ctx.rt)?;
                let s = new_val.as_str();
                ctx.rt.set_field(idx, &s)?;
                ctx.push(new_val);
            }
            Op::CompoundAssignIndex(arr, bop) => {
                let rhs = ctx.pop();
                let key_val = ctx.pop();
                // POSIX: numeric subscripts are stringified via CONVFMT. Read
                // and write must use the *same* conversion: this op used to
                // read through `as_str_cow` and write through `into_string`, so
                // `CONVFMT = "%.2f"; a[1.23456] = 5; a[1.23456] += 1` read the
                // "1.23" entry, then stored the result under a second key
                // "1.23456" — one array, two entries, increment lost.
                //
                // Both go through the borrowed spelling: `a[$1] += 1` is the
                // shape of every counting one-liner, and building an owned key
                // per record cost an allocation the array's integer half then
                // threw away.
                let mut kbuf = crate::runtime::KeyBuf::new();
                let key = ctx.rt.array_key_bytes_in(&key_val, &mut kbuf);
                let name = ctx.cp.strings.get(arr);
                let old = ctx.array_elem_get_bytes(name, key.as_ref());
                let new_val = apply_binop(bop, &old, &rhs, ctx.rt.bignum, ctx.rt)?;
                ctx.array_elem_set_bytes(name, key.as_ref(), new_val.clone());
                ctx.push(new_val);
            }

            Op::IncDecVar(idx, kind) => {
                let delta = incdec_delta(kind);
                if ctx.rt.bignum {
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let pushed =
                        ctx.with_short_pool_name_mut(idx, |ctx, name| -> Result<Value> {
                            let old = match ctx.var_value_cow(name) {
                                Cow::Borrowed(v) => v.clone(),
                                Cow::Owned(v) => v,
                            };
                            let old_f = value_to_float(&old, prec, round);
                            let d = Float::with_val(prec, delta);
                            let new_f = Float::with_val_round(prec, &old_f + &d, round).0;
                            ctx.set_var(name, Value::Mpfr(new_f.clone()))?;
                            Ok(match kind {
                                IncDecOp::PreInc | IncDecOp::PreDec => Value::Mpfr(new_f),
                                IncDecOp::PostInc | IncDecOp::PostDec => Value::Mpfr(old_f),
                            })
                        })?;
                    ctx.push(pushed);
                } else {
                    let (old_n, new_n) =
                        ctx.with_short_pool_name_mut(idx, |ctx, name| -> Result<(f64, f64)> {
                            let old_n = match ctx.var_value_cow(name) {
                                Cow::Borrowed(v) => v.as_number(),
                                Cow::Owned(v) => v.as_number(),
                            };
                            let new_n = old_n + delta;
                            ctx.set_var(name, Value::Num(new_n))?;
                            Ok((old_n, new_n))
                        })?;
                    ctx.push(Value::Num(incdec_push(kind, old_n, new_n)));
                }
            }
            Op::IncrVar(idx) => {
                if ctx.rt.bignum {
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    ctx.with_short_pool_name_mut(idx, |ctx, name| -> Result<()> {
                        let old = match ctx.var_value_cow(name) {
                            Cow::Borrowed(v) => v.clone(),
                            Cow::Owned(v) => v,
                        };
                        let old_f = value_to_float(&old, prec, round);
                        let d = Float::with_val(prec, 1.0);
                        let new_f = Float::with_val_round(prec, &old_f + &d, round).0;
                        ctx.set_var(name, Value::Mpfr(new_f))?;
                        Ok(())
                    })?;
                } else {
                    ctx.with_short_pool_name_mut(idx, |ctx, name| -> Result<()> {
                        let n = match ctx.var_value_cow(name) {
                            Cow::Borrowed(v) => v.as_number(),
                            Cow::Owned(v) => v.as_number(),
                        };
                        ctx.set_var(name, Value::Num(n + 1.0))?;
                        Ok(())
                    })?;
                }
            }
            Op::DecrVar(idx) => {
                if ctx.rt.bignum {
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    ctx.with_short_pool_name_mut(idx, |ctx, name| -> Result<()> {
                        let old = match ctx.var_value_cow(name) {
                            Cow::Borrowed(v) => v.clone(),
                            Cow::Owned(v) => v,
                        };
                        let old_f = value_to_float(&old, prec, round);
                        let d = Float::with_val(prec, 1.0);
                        let new_f = Float::with_val_round(prec, &old_f - &d, round).0;
                        ctx.set_var(name, Value::Mpfr(new_f))?;
                        Ok(())
                    })?;
                } else {
                    ctx.with_short_pool_name_mut(idx, |ctx, name| -> Result<()> {
                        let n = match ctx.var_value_cow(name) {
                            Cow::Borrowed(v) => v.as_number(),
                            Cow::Owned(v) => v.as_number(),
                        };
                        ctx.set_var(name, Value::Num(n - 1.0))?;
                        Ok(())
                    })?;
                }
            }
            Op::IncDecSlot(slot, kind) => {
                let delta = incdec_delta(kind);
                if ctx.rt.bignum {
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let old = ctx.rt.slots[slot as usize].clone();
                    let old_f = value_to_float(&old, prec, round);
                    let d = Float::with_val(prec, delta);
                    let new_f = Float::with_val_round(prec, &old_f + &d, round).0;
                    let ret = match kind {
                        IncDecOp::PreInc | IncDecOp::PreDec => Value::Mpfr(new_f.clone()),
                        IncDecOp::PostInc | IncDecOp::PostDec => Value::Mpfr(old_f),
                    };
                    ctx.rt.slots[slot as usize] = Value::Mpfr(new_f);
                    ctx.push(ret);
                } else {
                    let old_n = match &ctx.rt.slots[slot as usize] {
                        Value::Num(v) => *v,
                        other => other.as_number(),
                    };
                    let new_n = old_n + delta;
                    ctx.rt.slots[slot as usize] = Value::Num(new_n);
                    ctx.push(Value::Num(incdec_push(kind, old_n, new_n)));
                }
            }
            Op::IncDecField(kind) => {
                let idx = ctx.pop().as_number() as i32;
                let delta = incdec_delta(kind);
                if ctx.rt.bignum {
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let old = ctx.rt.field(idx)?;
                    let old_f = value_to_float(&old, prec, round);
                    let d = Float::with_val(prec, delta);
                    let new_f = Float::with_val_round(prec, &old_f + &d, round).0;
                    let ret = match kind {
                        IncDecOp::PreInc | IncDecOp::PreDec => Value::Mpfr(new_f.clone()),
                        IncDecOp::PostInc | IncDecOp::PostDec => Value::Mpfr(old_f),
                    };
                    ctx.rt.set_field_from_mpfr(idx, &new_f)?;
                    ctx.push(ret);
                } else {
                    let old_n = ctx.rt.field(idx)?.as_number();
                    let new_n = old_n + delta;
                    ctx.rt.set_field_num(idx, new_n)?;
                    ctx.push(Value::Num(incdec_push(kind, old_n, new_n)));
                }
            }
            Op::IncDecIndex(arr, kind) => {
                // POSIX: numeric subscripts are stringified via CONVFMT, the
                // same conversion the store path uses. `into_string` renders
                // the number at full precision instead, so `a[x]++` targeted a
                // different entry from the `a[x] = …` that created it.
                let key_val = ctx.pop();
                let key = ctx.rt.value_to_array_key(&key_val);
                let name = ctx.cp.strings.get(arr);
                let delta = incdec_delta(kind);
                if ctx.rt.bignum {
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let old = ctx.array_elem_get(name, &key);
                    let old_f = value_to_float(&old, prec, round);
                    let d = Float::with_val(prec, delta);
                    let new_f = Float::with_val_round(prec, &old_f + &d, round).0;
                    let ret = match kind {
                        IncDecOp::PreInc | IncDecOp::PreDec => Value::Mpfr(new_f.clone()),
                        IncDecOp::PostInc | IncDecOp::PostDec => Value::Mpfr(old_f),
                    };
                    ctx.array_elem_set(name, key, Value::Mpfr(new_f));
                    ctx.push(ret);
                } else {
                    let old_n = ctx.array_elem_get(name, &key).as_number();
                    let new_n = old_n + delta;
                    ctx.array_elem_set(name, key, Value::Num(new_n));
                    ctx.push(Value::Num(incdec_push(kind, old_n, new_n)));
                }
            }

            // ── Arithmetic ──────────────────────────────────────────────
            Op::Add => {
                if ctx.rt.bignum {
                    let b = ctx.pop();
                    let a = ctx.pop();
                    a.reject_if_array_scalar()?;
                    b.reject_if_array_scalar()?;
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let fa = value_to_float(&a, prec, round);
                    let fb = value_to_float(&b, prec, round);
                    ctx.push(Value::Mpfr(Float::with_val_round(prec, &fa + &fb, round).0));
                } else {
                    let b = ctx.pop();
                    let a = ctx.pop();
                    a.reject_if_array_scalar()?;
                    b.reject_if_array_scalar()?;
                    ctx.push(Value::Num(a.as_number() + b.as_number()));
                }
            }
            Op::Sub => {
                if ctx.rt.bignum {
                    let b = ctx.pop();
                    let a = ctx.pop();
                    a.reject_if_array_scalar()?;
                    b.reject_if_array_scalar()?;
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let fa = value_to_float(&a, prec, round);
                    let fb = value_to_float(&b, prec, round);
                    ctx.push(Value::Mpfr(Float::with_val_round(prec, &fa - &fb, round).0));
                } else {
                    let b = ctx.pop();
                    let a = ctx.pop();
                    a.reject_if_array_scalar()?;
                    b.reject_if_array_scalar()?;
                    ctx.push(Value::Num(a.as_number() - b.as_number()));
                }
            }
            Op::Mul => {
                if ctx.rt.bignum {
                    let b = ctx.pop();
                    let a = ctx.pop();
                    a.reject_if_array_scalar()?;
                    b.reject_if_array_scalar()?;
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let fa = value_to_float(&a, prec, round);
                    let fb = value_to_float(&b, prec, round);
                    ctx.push(Value::Mpfr(Float::with_val_round(prec, &fa * &fb, round).0));
                } else {
                    let b = ctx.pop();
                    let a = ctx.pop();
                    a.reject_if_array_scalar()?;
                    b.reject_if_array_scalar()?;
                    ctx.push(Value::Num(a.as_number() * b.as_number()));
                }
            }
            Op::Div => {
                if ctx.rt.bignum {
                    let b = ctx.pop();
                    let a = ctx.pop();
                    a.reject_if_array_scalar()?;
                    b.reject_if_array_scalar()?;
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let fa = value_to_float(&a, prec, round);
                    let fb = value_to_float(&b, prec, round);
                    if fb.is_zero() {
                        return Err(Error::Runtime("division by zero attempted".into()));
                    }
                    ctx.push(Value::Mpfr(Float::with_val_round(prec, &fa / &fb, round).0));
                } else {
                    let b = ctx.pop();
                    let a = ctx.pop();
                    a.reject_if_array_scalar()?;
                    b.reject_if_array_scalar()?;
                    let bn = b.as_number();
                    let an = a.as_number();
                    if bn == 0.0 {
                        return Err(Error::Runtime("division by zero attempted".into()));
                    }
                    ctx.push(Value::Num(an / bn));
                }
            }
            Op::Mod => {
                if ctx.rt.bignum {
                    let b = ctx.pop();
                    let a = ctx.pop();
                    a.reject_if_array_scalar()?;
                    b.reject_if_array_scalar()?;
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let fa = value_to_float(&a, prec, round);
                    let fb = value_to_float(&b, prec, round);
                    if fb.is_zero() {
                        return Err(Error::Runtime("division by zero attempted in `%'".into()));
                    }
                    ctx.push(Value::Mpfr(Float::with_val_round(prec, &fa % &fb, round).0));
                } else {
                    let b = ctx.pop();
                    let a = ctx.pop();
                    a.reject_if_array_scalar()?;
                    b.reject_if_array_scalar()?;
                    let bn = b.as_number();
                    let an = a.as_number();
                    if bn == 0.0 {
                        return Err(Error::Runtime("division by zero attempted in `%'".into()));
                    }
                    ctx.push(Value::Num(an % bn));
                }
            }
            Op::Pow => {
                if ctx.rt.bignum {
                    let b = ctx.pop();
                    let a = ctx.pop();
                    a.reject_if_array_scalar()?;
                    b.reject_if_array_scalar()?;
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let fa = value_to_float(&a, prec, round);
                    let fb = value_to_float(&b, prec, round);
                    ctx.push(Value::Mpfr(
                        Float::with_val_round(prec, fa.pow(&fb), round).0,
                    ));
                } else {
                    let b = ctx.pop();
                    let a = ctx.pop();
                    a.reject_if_array_scalar()?;
                    b.reject_if_array_scalar()?;
                    ctx.push(Value::Num(a.as_number().powf(b.as_number())));
                }
            }

            // ── Comparison (POSIX-aware) ────────────────────────────────
            Op::CmpEq => {
                let b = ctx.pop();
                let a = ctx.pop();
                a.reject_if_array_scalar()?;
                b.reject_if_array_scalar()?;
                let ic = ctx.rt.ignore_case_flag();
                ctx.push(awk_cmp_eq(&a, &b, ic, ctx.rt));
            }
            Op::CmpNe => {
                let b = ctx.pop();
                let a = ctx.pop();
                a.reject_if_array_scalar()?;
                b.reject_if_array_scalar()?;
                let ic = ctx.rt.ignore_case_flag();
                let eq = awk_cmp_eq(&a, &b, ic, ctx.rt);
                ctx.push(Value::Num(if eq.as_number() != 0.0 { 0.0 } else { 1.0 }));
            }
            Op::CmpLt => {
                let b = ctx.pop();
                let a = ctx.pop();
                a.reject_if_array_scalar()?;
                b.reject_if_array_scalar()?;
                let ic = ctx.rt.ignore_case_flag();
                ctx.push(awk_cmp_rel(BinOp::Lt, &a, &b, ic, ctx.rt));
            }
            Op::CmpLe => {
                let b = ctx.pop();
                let a = ctx.pop();
                a.reject_if_array_scalar()?;
                b.reject_if_array_scalar()?;
                let ic = ctx.rt.ignore_case_flag();
                ctx.push(awk_cmp_rel(BinOp::Le, &a, &b, ic, ctx.rt));
            }
            Op::CmpGt => {
                let b = ctx.pop();
                let a = ctx.pop();
                a.reject_if_array_scalar()?;
                b.reject_if_array_scalar()?;
                let ic = ctx.rt.ignore_case_flag();
                ctx.push(awk_cmp_rel(BinOp::Gt, &a, &b, ic, ctx.rt));
            }
            Op::CmpGe => {
                let b = ctx.pop();
                let a = ctx.pop();
                a.reject_if_array_scalar()?;
                b.reject_if_array_scalar()?;
                let ic = ctx.rt.ignore_case_flag();
                ctx.push(awk_cmp_rel(BinOp::Ge, &a, &b, ic, ctx.rt));
            }

            // ── String / regex ──────────────────────────────────────────
            Op::Concat => {
                let b = ctx.pop();
                let a = ctx.pop();
                a.reject_if_array_scalar()?;
                b.reject_if_array_scalar()?;
                let mut s = concat_take_left(ctx.rt, a);
                concat_push_right(ctx.rt, &mut s, b);
                // POSIX: the result of a concatenation is a *string*, never a
                // numeric string — even when both operands were. So
                // `$1 ""` of a field holding "06" compares against 6 as a
                // string and answers 0, which is what gawk, mawk and
                // one-true-awk all do. awkrs used to keep the strnum-carrying
                // `Value::Str` unless *both* sides were literals.
                ctx.push(Value::StrLit(s));
            }
            // `s = s …` fused: grow the slot's own string instead of cloning it
            // out (`GetSlot`), concatenating onto the clone, and cloning the
            // result back in (`SetSlot`). Those two copies per iteration are
            // what made an append loop quadratic in the length it builds.
            // Produces exactly what the three-op spelling produced, `StrLit`
            // result kind included — the conversions are the same two helpers
            // `Op::Concat` uses.
            Op::AppendSlot(slot) => {
                let b = ctx.pop();
                b.reject_if_array_scalar()?;
                let i = slot as usize;
                ctx.rt.slots[i].reject_if_array_scalar()?;
                // The common case: take the string out of the slot, leaving an
                // empty one behind, and reuse that same allocation.
                let held = match &mut ctx.rt.slots[i] {
                    Value::Str(s) | Value::StrLit(s) | Value::Regexp(s) => Some(std::mem::take(s)),
                    _ => None,
                };
                let mut s = match held {
                    Some(s) => s,
                    None => concat_take_left(ctx.rt, ctx.rt.slots[i].clone()),
                };
                concat_push_right(ctx.rt, &mut s, b);
                ctx.rt.slots[i] = Value::StrLit(s);
                ctx.rt.touch_slot(i);
            }
            Op::RegexMatch => {
                let pat_v = ctx.pop();
                pat_v.reject_if_array_scalar()?;
                // A *dynamic* regex is the string value of the operand, so a
                // number becomes a pattern through CONVFMT exactly like any
                // other coercion: `CONVFMT="%.2f"; x=1.23456; "a1.23b" ~ x` is
                // the pattern `1.23` and matches in all three references. Only
                // the subject side used to convert this way.
                let pat = ctx.rt.value_to_bytes_convfmt(&pat_v).into_owned();
                let v = ctx.pop();
                v.reject_if_array_scalar()?;
                // The subject matches as bytes. The engine is
                // `regex::bytes::Regex`, so a pattern naming a byte that is not
                // part of valid UTF-8 can find it — rendering the subject first
                // replaced that byte with `U+FFFD` and the match always failed.
                let s = ctx.rt.value_to_bytes_convfmt(&v).into_owned();
                ctx.rt.ensure_regex_bytes(&pat).map_err(Error::Runtime)?;
                let m = ctx.rt.regex_ref_bytes(&pat).is_match(&s);
                ctx.push(Value::Num(if m { 1.0 } else { 0.0 }));
            }
            Op::RegexNotMatch => {
                let pat_v = ctx.pop();
                pat_v.reject_if_array_scalar()?;
                let pat = ctx.rt.value_to_bytes_convfmt(&pat_v).into_owned();
                let v = ctx.pop();
                v.reject_if_array_scalar()?;
                // The subject matches as bytes. The engine is
                // `regex::bytes::Regex`, so a pattern naming a byte that is not
                // part of valid UTF-8 can find it — rendering the subject first
                // replaced that byte with `U+FFFD` and the match always failed.
                let s = ctx.rt.value_to_bytes_convfmt(&v).into_owned();
                ctx.rt.ensure_regex_bytes(&pat).map_err(Error::Runtime)?;
                let m = ctx.rt.regex_ref_bytes(&pat).is_match(&s);
                ctx.push(Value::Num(if !m { 1.0 } else { 0.0 }));
            }

            // ── Unary ───────────────────────────────────────────────────
            Op::Neg => {
                if ctx.rt.bignum {
                    let v = ctx.pop();
                    v.reject_if_array_scalar()?;
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let f = value_to_float(&v, prec, round);
                    ctx.push(Value::Mpfr(Float::with_val_round(prec, -f, round).0));
                } else {
                    let v = ctx.pop();
                    v.reject_if_array_scalar()?;
                    ctx.push(Value::Num(-v.as_number()));
                }
            }
            Op::Pos => {
                if ctx.rt.bignum {
                    let v = ctx.pop();
                    v.reject_if_array_scalar()?;
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let f = value_to_float(&v, prec, round);
                    ctx.push(Value::Mpfr(Float::with_val_round(prec, f, round).0));
                } else {
                    let v = ctx.pop();
                    v.reject_if_array_scalar()?;
                    ctx.push(Value::Num(v.as_number()));
                }
            }
            Op::Not => {
                let v = ctx.pop();
                ctx.push(Value::Num(if truthy(&v)? { 0.0 } else { 1.0 }));
            }
            Op::ToBool => {
                let v = ctx.pop();
                ctx.push(Value::Num(if truthy(&v)? { 1.0 } else { 0.0 }));
            }

            // ── Control flow ────────────────────────────────────────────
            Op::Jump(target) => {
                pc = target;
                continue;
            }
            Op::JumpIfFalsePop(target) => {
                let v = ctx.pop();
                if !truthy(&v)? {
                    pc = target;
                    continue;
                }
            }
            Op::JumpIfTruePop(target) => {
                let v = ctx.pop();
                if truthy(&v)? {
                    pc = target;
                    continue;
                }
            }

            // ── Print / Printf ──────────────────────────────────────────
            Op::Print { argc, redir } => exec_print(ctx, argc, redir, false)?,
            Op::Printf { argc, redir } => exec_print(ctx, argc, redir, true)?,

            // ── Flow signals ────────────────────────────────────────────
            Op::Next => return Ok(VmSignal::Next),
            Op::NextFile => return Ok(VmSignal::NextFile),
            Op::ExitWithCode => {
                let code = ctx.pop().as_number() as i32;
                ctx.rt.exit_code = code;
                ctx.rt.exit_pending = true;
                return Ok(VmSignal::ExitPending);
            }
            Op::ExitDefault => {
                // POSIX: `exit` with no expression leaves the exit status
                // unchanged. `BEGIN { exit 3 } END { exit }` therefore still
                // exits 3 — gawk, mawk and one-true-awk all agree. Zeroing
                // `exit_code` here would discard the status an earlier
                // `exit <expr>` had already set.
                ctx.rt.exit_pending = true;
                return Ok(VmSignal::ExitPending);
            }
            Op::ReturnVal => {
                let v = ctx.pop();
                return Ok(VmSignal::Return(v));
            }
            // A bare `return` (and falling off the end of a function) yields the
            // *uninitialized* value, not the empty string: gawk, mawk and
            // one-true-awk all print 1 for
            // `function f(){ return } BEGIN{ print (f() == 0) }`. Returning
            // `Str("")` made that 0 because a real string never compares equal
            // to a number.
            Op::ReturnEmpty => return Ok(VmSignal::Return(Value::Uninit)),

            // ── Function calls ──────────────────────────────────────────
            // `exec_call_builtin` also dispatches *user* functions — the
            // compiler emits `CallBuiltin` for a call whose arguments need no
            // array binding — so this path raises `Error::Exit` for `exit` too.
            Op::CallBuiltin(name_idx, argc) => {
                let name = ctx.str_ref(name_idx).to_string();
                match exec_call_builtin(ctx, &name, argc) {
                    Ok(()) => {}
                    Err(e) => return exit_signal_or(e),
                }
            }
            Op::CallIndirect(argc) => {
                let name = ctx.pop().into_string();
                match exec_call_indirect(ctx, &name, argc) {
                    Ok(()) => {}
                    Err(e) => return exit_signal_or(e),
                }
            }
            Op::CallUser(name_idx, argc) => {
                let name = ctx.str_ref(name_idx).to_string();
                match exec_call_user(ctx, &name, argc) {
                    Ok(()) => {}
                    Err(e) => return exit_signal_or(e),
                }
            }
            Op::CallUserBindArrays(name_idx, argc) => {
                let name = ctx.str_ref(name_idx).to_string();
                match exec_call_user_bind_arrays(ctx, &name, argc) {
                    Ok(()) => {}
                    Err(e) => return exit_signal_or(e),
                }
            }

            // gawk arrays of arrays (see vm_subarray.rs).
            Op::SubGet(..)
            | Op::SubSet(..)
            | Op::SubCompound(..)
            | Op::SubIncDec(..)
            | Op::SubIn(..)
            | Op::SubDelete(..)
            | Op::SubForInStart(..)
            | Op::ElemAny(..)
            | Op::ElemRef(..)
            | Op::ElemBind { .. }
            | Op::ElemUnbind(_) => vm_subarray::exec_subarray_op(ctx, &ops[pc])?,

            // ── Array ops ───────────────────────────────────────────────
            Op::InArray(arr) => {
                let key_val = ctx.pop();
                // POSIX: numeric subscripts are stringified via CONVFMT — the
                // same conversion the store path uses, so that `a[x] = 1;
                // (x in a)` is true for every x. Borrowed: a membership test
                // does not store the key.
                let mut kbuf = crate::runtime::KeyBuf::new();
                let k = ctx.rt.array_key_bytes_in(&key_val, &mut kbuf);
                let name = ctx.str_ref(arr).to_string();
                let b = if name == "SYMTAB" {
                    ctx.symtab_has(&String::from_utf8_lossy(k.as_ref()))
                } else {
                    // The innermost function frame's parameter or local of
                    // that name, else the global. The test types the name as
                    // an array, as in gawk: after `if (1 in a)`, `typeof(a)`
                    // is "array". On a scalar it is gawk's "attempt to use
                    // scalar `x' as an array".
                    let k = k.into_owned();
                    ctx.root_array_mut(&name)?.contains_key_bytes(&k)
                };
                ctx.push(Value::Num(if b { 1.0 } else { 0.0 }));
            }
            Op::DeleteArray(arr) => {
                let name = ctx.str_ref(arr).to_string();
                // `delete x` empties the array and types an unassigned name as
                // one: gawk answers `array` for `delete x; print typeof(x)` and
                // then rejects `x = 1`. On a scalar it is gawk's "attempt to
                // use scalar `x' as an array".
                if name == "SYMTAB" {
                    ctx.rt.array_delete(&name, None);
                } else {
                    ctx.root_array_mut(&name)?.clear();
                }
            }
            Op::DeleteElem(arr) => {
                let key_val = ctx.pop();
                // POSIX: numeric subscripts are stringified via CONVFMT — the
                // same conversion the store path uses, so `delete a[x]` removes
                // the entry `a[x] = …` created.
                let k = ctx.rt.value_to_array_key(&key_val);
                let name = ctx.cp.strings.get(arr);
                if name == "SYMTAB" {
                    ctx.symtab_delete(k.as_ref());
                } else {
                    // The innermost function frame's parameter or local of
                    // that name, else the global; like `delete x` it types an
                    // unassigned name as an array.
                    ctx.root_array_mut(name)?.remove(k.as_str());
                }
            }

            // ── Multi-dimensional array key ─────────────────────────────
            Op::JoinArrayKey(n) => {
                let sep = ctx
                    .rt
                    .vars
                    .get("SUBSEP")
                    .map(|v| v.as_str())
                    .unwrap_or_else(|| "\x1c".into());
                let n = n as usize;
                let start = ctx.stack.len() - n;
                // POSIX: each subscript is converted the same way a single
                // subscript is — integral values exactly, everything else via
                // CONVFMT. `as_str()` bypassed CONVFMT, so
                // `CONVFMT="%.2f"; A[1.234,2]` keyed on "1.234" where gawk,
                // mawk and one-true-awk all key on "1.23".
                let vals: Vec<Value> = ctx.stack.drain(start..).collect();
                let parts: Vec<String> =
                    vals.iter().map(|v| ctx.rt.value_to_array_key(v)).collect();
                ctx.push(Value::Str(parts.join(&sep).into()));
            }

            // ── Getline ─────────────────────────────────────────────────
            Op::GetLine {
                target,
                source,
                push_result,
            } => exec_getline(ctx, target, source, push_result)?,

            // ── Sub / Gsub ──────────────────────────────────────────────
            Op::SubFn(target) => exec_sub(ctx, target, false)?,
            Op::GsubFn(target) => exec_sub(ctx, target, true)?,

            // ── Split ───────────────────────────────────────────────────
            Op::Split { arr, has_fs, seps } => {
                let fs = has_fs.then(|| ctx.pop());
                let s = ctx.pop();
                let arr = ctx.str_ref(arr).to_string();
                let seps = seps.map(|i| ctx.str_ref(i).to_string());
                let n = exec_split(ctx, &s, &arr, fs, seps.as_deref())?;
                ctx.push(Value::Num(n));
            }

            // ── Patsplit ────────────────────────────────────────────────
            Op::Patsplit { arr, has_fp, seps } => {
                let fp = has_fp.then(|| ctx.pop());
                let s = ctx.pop();
                let arr = ctx.str_ref(arr).to_string();
                let seps = seps.map(|i| ctx.str_ref(i).to_string());
                let n = exec_patsplit(ctx, &s, &arr, fp, seps.as_deref())?;
                ctx.push(Value::Num(n));
            }

            // ── Match builtin ───────────────────────────────────────────
            Op::MatchBuiltin { arr } => {
                let re = ctx.pop();
                let s = ctx.pop();
                let arr = arr.map(|i| ctx.str_ref(i).to_string());
                let n = exec_match(ctx, &s, &re, arr.as_deref())?;
                ctx.push(Value::Num(n));
            }

            // ── ForIn ───────────────────────────────────────────────────
            Op::ForInStart(arr) => {
                let name = ctx.str_ref(arr).to_string();
                // gawk parity: `for (k in x)` types an unassigned `x` as an
                // array (`typeof(x)` is then "array"), and on a scalar `x`
                // raises "attempt to use scalar `x' as an array".
                if name != "SYMTAB" {
                    ctx.root_array_mut(&name)?;
                }
                let keys = ctx.for_in_keys(name.as_str())?;
                ctx.for_in_iters.push(ForInState { keys, index: 0 });
            }
            Op::ForInNext { var, end_jump } => {
                let state = ctx.for_in_iters.last_mut().unwrap();
                if state.index >= state.keys.len() {
                    pc = end_jump;
                    continue;
                }
                // Move key out of the snapshot vec — avoids cloning each `String`.
                let key = mem::take(&mut state.keys[state.index]);
                state.index += 1;
                // An array index is a string, never a numeric string: gawk and
                // one-true-awk compare `k < 9` for `k == "10"` as strings.
                ctx.set_var_interned(var, Value::StrLit(key))?;
            }
            Op::ForInEnd => {
                ctx.for_in_iters.pop();
            }

            // ── Stack ───────────────────────────────────────────────────
            Op::Pop => {
                ctx.pop();
            }
            Op::Dup => {
                let v = ctx.peek().clone();
                ctx.push(v);
            }
            Op::Swap => {
                let n = ctx.stack.len();
                ctx.stack.swap(n - 1, n - 2);
            }
            Op::Asort { src, dest, how } => {
                let how = how.then(|| ctx.pop());
                let src = ctx.str_ref(src).to_string();
                let dest = dest.map(|i| ctx.str_ref(i).to_string());
                let n = exec_asort(ctx, &src, dest.as_deref(), how, true)?;
                ctx.push(Value::Num(n));
            }
            Op::Asorti { src, dest, how } => {
                let how = how.then(|| ctx.pop());
                let src = ctx.str_ref(src).to_string();
                let dest = dest.map(|i| ctx.str_ref(i).to_string());
                let n = exec_asort(ctx, &src, dest.as_deref(), how, false)?;
                ctx.push(Value::Num(n));
            }

            // ── Pattern helpers ─────────────────────────────────────────
            Op::MatchRegexp(idx) => {
                let pat = ctx.str_ref(idx).to_string();
                ctx.rt.ensure_regex(&pat).map_err(Error::Runtime)?;
                let m = ctx
                    .rt
                    .regex_ref(&pat)
                    .is_match(ctx.rt.record.to_str_lossy().as_bytes());
                ctx.push(Value::Num(if m { 1.0 } else { 0.0 }));
            }

            // ── Fused opcodes ──────────────────────────────────────────
            Op::ConcatPoolStr(idx) => {
                // POSIX: number→string in concat context uses CONVFMT. The
                // generic `Value::into_string()` path calls `format_number`
                // which ignores CONVFMT; we must dispatch on `Value::Num`/
                // `Value::Mpfr` here to honor the user-visible format global.
                let v = ctx.pop();
                // Same guard `Op::Concat` carries. `a ""` folds the literal into
                // this fused opcode, which is exactly the spelling that reaches
                // for an array's string value, so omitting it here let
                // `f = a ""` through while `f = a b` was correctly rejected.
                v.reject_if_array_scalar()?;
                // Through `concat_take_left`, not `into_string`: the latter
                // renders, so `$1 "-"` of a field holding a byte that is not
                // part of valid UTF-8 lost it here while the unfused `Op::Concat`
                // beside it kept it.
                let mut s = concat_take_left(ctx.rt, v);
                let pool_str = ctx.cp.strings.get(idx);
                s.push_str(pool_str);
                // Same rule as `Op::Concat`: a concatenation result is a plain
                // string, so it never participates in a numeric comparison.
                ctx.push(Value::StrLit(s));
            }
            Op::GetNR => ctx.push(Value::Num(ctx.rt.nr)),
            Op::GetFNR => ctx.push(Value::Num(ctx.rt.fnr)),
            Op::GetNF => {
                let nf = ctx.rt.nf() as f64;
                ctx.push(Value::Num(nf));
            }
            Op::PushFieldNum(field) => {
                let n = ctx.rt.field_as_number(field as i32)?;
                ctx.push(Value::Num(n));
            }
            Op::AddFieldToSlot { field, slot } => {
                let field_val = ctx.rt.field_as_number(field as i32)?;
                let old = match &ctx.rt.slots[slot as usize] {
                    Value::Num(v) => *v,
                    other => other.as_number(),
                };
                ctx.rt.slots[slot as usize] = Value::Num(old + field_val);
            }
            Op::PrintFieldStdout(field) => {
                if let Some(ref mut buf) = ctx.print_out {
                    // Parallel capture path: build string, push to capture buffer.
                    let val = ctx.rt.field(field as i32)?;
                    let ors = String::from_utf8_lossy(&ctx.rt.ors_bytes).into_owned();
                    let s = format!("{}{}", val.as_str(), ors);
                    buf.push(s);
                } else {
                    ctx.rt.print_field_to_buf(field as usize);
                    let mut ors_local = [0u8; 64];
                    let ors_len = ctx.rt.ors_bytes.len().min(64);
                    ors_local[..ors_len].copy_from_slice(&ctx.rt.ors_bytes[..ors_len]);
                    ctx.rt.print_buf.extend_from_slice(&ors_local[..ors_len]);
                }
            }
            Op::IncrSlot(slot) => {
                let s = slot as usize;
                ctx.rt.slots[s].reject_if_array_scalar()?;
                if ctx.rt.bignum {
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let old = ctx.rt.slots[s].clone();
                    let old_f = value_to_float(&old, prec, round);
                    let d = Float::with_val(prec, 1.0);
                    let new_f = Float::with_val_round(prec, &old_f + &d, round).0;
                    ctx.rt.slots[s] = Value::Mpfr(new_f);
                } else {
                    let n = match &ctx.rt.slots[s] {
                        Value::Num(v) => *v,
                        other => other.as_number(),
                    };
                    ctx.rt.slots[s] = Value::Num(n + 1.0);
                }
            }
            Op::DecrSlot(slot) => {
                let s = slot as usize;
                ctx.rt.slots[s].reject_if_array_scalar()?;
                if ctx.rt.bignum {
                    let prec = ctx.rt.mpfr_prec_bits();
                    let round = ctx.rt.mpfr_round();
                    let old = ctx.rt.slots[s].clone();
                    let old_f = value_to_float(&old, prec, round);
                    let d = Float::with_val(prec, 1.0);
                    let new_f = Float::with_val_round(prec, &old_f - &d, round).0;
                    ctx.rt.slots[s] = Value::Mpfr(new_f);
                } else {
                    let n = match &ctx.rt.slots[s] {
                        Value::Num(v) => *v,
                        other => other.as_number(),
                    };
                    ctx.rt.slots[s] = Value::Num(n - 1.0);
                }
            }
            Op::AddSlotToSlot { src, dst } => {
                let sv = match &ctx.rt.slots[src as usize] {
                    Value::Num(v) => *v,
                    other => other.as_number(),
                };
                let dv = match &ctx.rt.slots[dst as usize] {
                    Value::Num(v) => *v,
                    other => other.as_number(),
                };
                ctx.rt.slots[dst as usize] = Value::Num(dv + sv);
            }
            Op::AddMulFieldsToSlot { f1, f2, slot } => {
                let p = ctx.rt.field_as_number(f1 as i32)? * ctx.rt.field_as_number(f2 as i32)?;
                let old = match &ctx.rt.slots[slot as usize] {
                    Value::Num(v) => *v,
                    other => other.as_number(),
                };
                ctx.rt.slots[slot as usize] = Value::Num(old + p);
            }
            Op::ArrayFieldAddConst { arr, field, delta } => {
                let name = ctx.cp.strings.get(arr);
                ctx.array_field_add_delta(name, field as i32, delta)?;
            }
            Op::PrintFieldSepField { f1, sep, f2 } => {
                let sep_s = ctx.str_ref(sep).to_string();
                if let Some(ref mut buf) = ctx.print_out {
                    let ors_b = ctx.rt.ors_bytes.clone();
                    let v1 = ctx.rt.field(f1 as i32)?.as_str();
                    let v2 = ctx.rt.field(f2 as i32)?.as_str();
                    let ors = String::from_utf8_lossy(&ors_b);
                    buf.push(format!("{v1}{sep_s}{v2}{ors}"));
                } else {
                    ctx.rt.print_field_to_buf(f1 as usize);
                    ctx.rt.print_buf.extend_from_slice(sep_s.as_bytes());
                    ctx.rt.print_field_to_buf(f2 as usize);
                    let mut ors_local = [0u8; 64];
                    let ors_len = ctx.rt.ors_bytes.len().min(64);
                    ors_local[..ors_len].copy_from_slice(&ctx.rt.ors_bytes[..ors_len]);
                    ctx.rt.print_buf.extend_from_slice(&ors_local[..ors_len]);
                }
            }
            Op::PrintThreeFieldsStdout { f1, f2, f3 } => {
                if let Some(ref mut buf) = ctx.print_out {
                    let ofs_b = ctx.rt.ofs_bytes.clone();
                    let ors_b = ctx.rt.ors_bytes.clone();
                    let v1 = ctx.rt.field(f1 as i32)?.as_str();
                    let v2 = ctx.rt.field(f2 as i32)?.as_str();
                    let v3 = ctx.rt.field(f3 as i32)?.as_str();
                    let ofs = String::from_utf8_lossy(&ofs_b);
                    let ors = String::from_utf8_lossy(&ors_b);
                    buf.push(format!("{v1}{ofs}{v2}{ofs}{v3}{ors}"));
                } else {
                    let mut ofs_local = [0u8; 64];
                    let ofs_len = ctx.rt.ofs_bytes.len().min(64);
                    ofs_local[..ofs_len].copy_from_slice(&ctx.rt.ofs_bytes[..ofs_len]);
                    let mut ors_local = [0u8; 64];
                    let ors_len = ctx.rt.ors_bytes.len().min(64);
                    ors_local[..ors_len].copy_from_slice(&ctx.rt.ors_bytes[..ors_len]);
                    ctx.rt.print_field_to_buf(f1 as usize);
                    ctx.rt.print_buf.extend_from_slice(&ofs_local[..ofs_len]);
                    ctx.rt.print_field_to_buf(f2 as usize);
                    ctx.rt.print_buf.extend_from_slice(&ofs_local[..ofs_len]);
                    ctx.rt.print_field_to_buf(f3 as usize);
                    ctx.rt.print_buf.extend_from_slice(&ors_local[..ors_len]);
                }
            }
            Op::JumpIfSlotGeNum {
                slot,
                limit,
                target,
            } => {
                let v = match &ctx.rt.slots[slot as usize] {
                    Value::Num(n) => *n,
                    other => other.as_number(),
                };
                if v >= limit {
                    pc = target;
                    continue;
                }
            }
            // ── Debugger ────────────────────────────────────────────────
            // Only present in `--dap` debug compiles. Record the line and, if
            // the debugger wants to stop here, snapshot the current scope and
            // block until the client resumes.
            Op::DebugLine(n) => {
                ctx.rt.cur_line = n;
                let stop = ctx
                    .rt
                    .debugger
                    .as_mut()
                    .is_some_and(|d| d.should_stop(n as usize));
                if stop {
                    let snap = build_debug_snapshot(ctx, n as usize);
                    if let Some(d) = ctx.rt.debugger.as_mut() {
                        if d.handle_pause(snap) == crate::debugger::DebugAction::Quit {
                            return Err(Error::Runtime("debugger: quit".into()));
                        }
                    }
                }
            }
        }
        pc += 1;
    }
    Ok(VmSignal::Normal)
}

/// Build a [`crate::dap::PauseSnapshot`] for the current VM state. Called from
/// the `Op::DebugLine` hook (debugger present), so it reads the live scope:
/// the innermost local frame, the global scalars (slots), and the global
/// arrays / specials (`vars`). Borrows `ctx` immutably — the caller must not
/// hold the debugger borrow across this call.
fn build_debug_snapshot(ctx: &VmCtx<'_>, line: usize) -> crate::dap::PauseSnapshot {
    use crate::dap::FrameSnap;

    let dbg = ctx.rt.debugger.as_ref();
    let file = dbg.map(|d| d.file.clone()).unwrap_or_default();
    let reason = if dbg.is_some_and(|d| d.pause_requested()) {
        "pause"
    } else if dbg.is_some_and(|d| d.is_line_breakpoint(line)) {
        "breakpoint"
    } else {
        "step"
    };

    // Call-stack frames, innermost first. `debug_call_stack` holds
    // (callee_name, call_site_line) per active call.
    let stack = &ctx.rt.debug_call_stack;
    let mut frames: Vec<FrameSnap> = Vec::with_capacity(stack.len() + 1);
    let cur_name = stack
        .last()
        .map(|(n, _)| n.clone())
        .unwrap_or_else(|| "main".to_string());
    frames.push(FrameSnap {
        name: cur_name,
        file: file.clone(),
        line,
    });
    for i in (0..stack.len()).rev() {
        let caller = if i == 0 {
            "main".to_string()
        } else {
            stack[i - 1].0.clone()
        };
        frames.push(FrameSnap {
            name: caller,
            file: file.clone(),
            line: stack[i].1,
        });
    }

    // Locals: the innermost function frame (if any).
    let locals: Vec<(String, &Value)> = ctx
        .locals
        .last()
        .map(|frame| {
            frame
                .vars
                .keys()
                .filter_map(|k| Some((k.clone(), ctx.local(k)?)))
                .collect()
        })
        .unwrap_or_default();

    // Globals: user scalars live in slots (by name via symtab_slot_map);
    // arrays and specials live in vars. Skip vars names already shown as slots.
    let mut globals: Vec<(String, &Value)> = Vec::new();
    for (name, &slot) in ctx.rt.symtab_slot_map.iter() {
        if let Some(v) = ctx.rt.slots.get(slot as usize) {
            globals.push((name.clone(), v));
        }
    }
    for (name, v) in ctx.rt.vars.iter() {
        if !ctx.rt.symtab_slot_map.contains_key(name) {
            globals.push((name.clone(), v));
        }
    }

    crate::dap::build_snapshot(file, line, reason, frames, &locals, &globals)
}

// ── Helper functions ────────────────────────────────────────────────────────

thread_local! {
    /// Set on the thread running [`crate::embed::run_program`]: program stdout
    /// stays in `Runtime::print_buf` for the caller, the stdout of `system()`
    /// and `print | "cmd"` children is piped back into it, and
    /// `getline < "/dev/stdin"` reads the embedded input.
    pub(crate) static EMBEDDED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Embedded run: length of `print_buf` at the last point the CLI would have
    /// written it to fd 1. A child's output is spliced in here, the position it
    /// takes on a real stdout shared between awk and the child.
    static EMBED_FLUSHED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Whether this thread is running [`crate::embed::run_program`].
pub(crate) fn embedded() -> bool {
    EMBEDDED.with(std::cell::Cell::get)
}

/// Flush the persistent stdout buffer. Called at file boundaries, not per-record.
/// In an embedded run the bytes stay buffered; only the flush point is recorded.
pub fn flush_print_buf(buf: &mut Vec<u8>) -> Result<()> {
    if embedded() {
        EMBED_FLUSHED.with(|at| at.set(buf.len()));
        return Ok(());
    }
    if !buf.is_empty() {
        let mut out = io::stdout().lock();
        out.write_all(buf).map_err(Error::Io)?;
        buf.clear();
    }
    Ok(())
}

/// Embedded run: insert a child's stdout into `buf` at the last flush point.
///
/// On the CLI the child writes straight to fd 1, after everything awk flushed
/// and ahead of what awk still holds buffered; this reproduces that order.
pub(crate) fn splice_child_output(buf: &mut Vec<u8>, out: &[u8]) {
    EMBED_FLUSHED.with(|at| {
        let pos = at.get().min(buf.len());
        buf.splice(pos..pos, out.iter().copied());
        at.set(pos + out.len());
    });
}

fn truthy(v: &Value) -> Result<bool> {
    v.truthy_cond()
}

fn incdec_delta(kind: IncDecOp) -> f64 {
    match kind {
        IncDecOp::PreInc | IncDecOp::PostInc => 1.0,
        IncDecOp::PreDec | IncDecOp::PostDec => -1.0,
    }
}

fn incdec_push(kind: IncDecOp, old_n: f64, new_n: f64) -> f64 {
    match kind {
        IncDecOp::PreInc | IncDecOp::PreDec => new_n,
        IncDecOp::PostInc | IncDecOp::PostDec => old_n,
    }
}

fn apply_binop(op: BinOp, old: &Value, rhs: &Value, use_mpfr: bool, rt: &Runtime) -> Result<Value> {
    crate::runtime::awk_binop_values(op, old, rhs, use_mpfr, rt)
}

/// The named counterpart to [`Value::reject_if_array_scalar`], for the sites
/// that know which identifier the array arrived under. gawk's wording verbatim:
/// `attempt to use array `x' in a scalar context`.
fn array_in_scalar_context(name: &str) -> Error {
    Error::Runtime(format!("attempt to use array `{name}' in a scalar context"))
}

/// gawk parity: subscript assignment (`x[k] = …`) requires `x` to be an array
/// (or unassigned). A pre-existing scalar value raises "attempt to use scalar
/// `x' as an array". Checks local frames first (function array-by-reference),
/// then globals.
fn check_array_target(ctx: &VmCtx<'_>, name: &str) -> Result<()> {
    match ctx.local(name) {
        Some(Value::Array(_) | Value::Uninit) => return Ok(()),
        None => {}
        Some(_) => {
            return Err(Error::Runtime(format!(
                "attempt to use scalar parameter `{name}' as an array"
            )));
        }
    }
    match ctx.rt.get_global_var(name) {
        Some(Value::Array(_)) | None | Some(Value::Uninit) => Ok(()),
        Some(_) => Err(Error::Runtime(format!(
            "attempt to use scalar `{name}' as an array"
        ))),
    }
}

/// POSIX string compare via `strcoll` on Unix.
fn locale_str_cmp(a: &str, b: &str) -> Ordering {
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

fn awk_cmp_eq(a: &Value, b: &Value, ignore_case: bool, rt: &Runtime) -> Value {
    if rt.bignum && a.is_numeric_str() && b.is_numeric_str() {
        let prec = rt.mpfr_prec_bits();
        let round = rt.mpfr_round();
        let fa = value_to_float(a, prec, round);
        let fb = value_to_float(b, prec, round);
        return Value::Num(if fa == fb { 1.0 } else { 0.0 });
    }
    // POSIX / gawk parity: numeric `==` is BIT-EXACT, not a fuzzy tolerance.
    // Previously awkrs used `(an - bn).abs() < f64::EPSILON` (~2.22e-16), which
    // wrongly reported `0.1 + 0.2 == 0.3` as true (the difference is 5.55e-17,
    // below EPSILON). gawk and POSIX awk return 0 for that comparison.
    if let (Value::Num(an), Value::Num(bn)) = (a, b) {
        return Value::Num(if an == bn { 1.0 } else { 0.0 });
    }
    if a.is_numeric_str() && b.is_numeric_str() {
        let an = a.as_number();
        let bn = b.as_number();
        return Value::Num(if an == bn { 1.0 } else { 0.0 });
    }
    // POSIX/gawk: string compare path — Num/Mpfr stringify via CONVFMT, not the
    // default %.6g. Without this, `BEGIN { CONVFMT="%.2f"; print 3.14159 == "3.14" }`
    // returns 0; gawk returns 1.
    let ls = value_to_str_convfmt(a, rt);
    let rs = value_to_str_convfmt(b, rt);
    if ignore_case {
        return Value::Num(if ls.eq_ignore_ascii_case(rs.as_ref()) {
            1.0
        } else {
            0.0
        });
    }
    let ord = locale_str_cmp(&ls, &rs);
    Value::Num(if ord == Ordering::Equal { 1.0 } else { 0.0 })
}

/// Stringify a value for the string-compare fallback path of `==` / `<` / etc.
/// Argument-order shim over [`Runtime::value_to_str_convfmt`], which is the single
/// definition of POSIX string coercion shared by the comparison path, the string
/// builtins and the dynamic-regex operands.
#[inline]
fn value_to_str_convfmt<'a>(v: &'a Value, rt: &Runtime) -> Cow<'a, str> {
    rt.value_to_str_convfmt(v)
}

fn awk_cmp_rel(op: BinOp, a: &Value, b: &Value, ignore_case: bool, rt: &Runtime) -> Value {
    if rt.bignum && a.is_numeric_str() && b.is_numeric_str() {
        let prec = rt.mpfr_prec_bits();
        let round = rt.mpfr_round();
        let fa = value_to_float(a, prec, round);
        let fb = value_to_float(b, prec, round);
        let ord = fa.partial_cmp(&fb).unwrap_or(Ordering::Equal);
        let ok = match op {
            BinOp::Lt => ord == Ordering::Less,
            BinOp::Le => matches!(ord, Ordering::Less | Ordering::Equal),
            BinOp::Gt => ord == Ordering::Greater,
            BinOp::Ge => matches!(ord, Ordering::Greater | Ordering::Equal),
            _ => unreachable!(),
        };
        return Value::Num(if ok { 1.0 } else { 0.0 });
    }
    // Fast path: both Num — skip is_numeric_str() entirely.
    if let (Value::Num(an), Value::Num(bn)) = (a, b) {
        let ok = match op {
            BinOp::Lt => an < bn,
            BinOp::Le => an <= bn,
            BinOp::Gt => an > bn,
            BinOp::Ge => an >= bn,
            _ => unreachable!(),
        };
        return Value::Num(if ok { 1.0 } else { 0.0 });
    }
    if a.is_numeric_str() && b.is_numeric_str() {
        let an = a.as_number();
        let bn = b.as_number();
        let ok = match op {
            BinOp::Lt => an < bn,
            BinOp::Le => an <= bn,
            BinOp::Gt => an > bn,
            BinOp::Ge => an >= bn,
            _ => unreachable!(),
        };
        return Value::Num(if ok { 1.0 } else { 0.0 });
    }
    // gawk parity: string compare path uses CONVFMT for Num/Mpfr stringification.
    let ls = value_to_str_convfmt(a, rt);
    let rs = value_to_str_convfmt(b, rt);
    let ord = if ignore_case {
        let la = ls.to_string().to_lowercase();
        let lb = rs.to_string().to_lowercase();
        locale_str_cmp(&Cow::Owned(la), &Cow::Owned(lb))
    } else {
        locale_str_cmp(&ls, &rs)
    };
    let ok = match op {
        BinOp::Lt => ord == Ordering::Less,
        BinOp::Le => matches!(ord, Ordering::Less | Ordering::Equal),
        BinOp::Gt => ord == Ordering::Greater,
        BinOp::Ge => matches!(ord, Ordering::Greater | Ordering::Equal),
        _ => unreachable!(),
    };
    Value::Num(if ok { 1.0 } else { 0.0 })
}

// ── Print / Printf ─────────────────────────────────────────────────────────

fn exec_print(ctx: &mut VmCtx<'_>, argc: u16, redir: RedirKind, is_printf: bool) -> Result<()> {
    // Pop redirect target (if any) first — it was pushed last
    let redir_path = if redir != RedirKind::Stdout {
        let v = ctx.pop();
        v.reject_if_array_scalar()?;
        Some(v.as_str())
    } else {
        None
    };

    let argc = argc as usize;

    if is_printf {
        if argc == 0 {
            return Err(Error::Runtime("`printf` needs a format string".into()));
        }
        let start = ctx.stack.len() - argc;
        let args: Vec<Value> = ctx.stack.drain(start..).collect();
        for a in &args {
            a.reject_if_array_scalar()?;
        }
        let fmt = args[0].as_str();
        let vals = &args[1..];
        let out = sprintf_simple(
            &fmt,
            vals,
            ctx.rt.numeric_decimal,
            ctx.rt.numeric_thousands_sep,
            ctx.rt,
        )?;
        // The formatted result goes out as bytes: `%s` and `%c` can carry one
        // that no `&str` could hold.
        let bytes = out.as_bytes_cow();
        emit_with_redir(ctx, &bytes, redir, redir_path.as_deref())?;
    } else if redir == RedirKind::Stdout && ctx.print_out.is_none() {
        // ── Fast path: write directly into rt.print_buf, zero intermediate allocs ──
        // Use full OFS/ORS byte slices (may be longer than a few bytes; gawk allows arbitrary ORS).
        let ofs_len = ctx.rt.ofs_bytes.len();
        let ors_len = ctx.rt.ors_bytes.len();

        if argc == 0 {
            ctx.rt.print_buf.extend_from_slice(ctx.rt.record.as_bytes());
        } else {
            let start = ctx.stack.len() - argc;
            for i in 0..argc {
                ctx.stack[start + i].reject_if_array_scalar()?;
            }
            ctx.rt.print_buf.reserve(
                argc.saturating_mul(32)
                    .saturating_add(ofs_len.saturating_mul(argc.saturating_sub(1)))
                    .saturating_add(ors_len),
            );
            for i in 0..argc {
                if i > 0 {
                    ctx.rt.print_buf.extend_from_slice(&ctx.rt.ofs_bytes);
                }
                let idx = start + i;
                match &ctx.stack[idx] {
                    Value::Num(n) => {
                        let t = ctx.rt.num_to_string_ofmt(*n);
                        ctx.rt.print_buf.extend_from_slice(t.as_bytes());
                    }
                    Value::Mpfr(f) => {
                        let t = ctx.rt.mpfr_to_string_ofmt(f);
                        ctx.rt.print_buf.extend_from_slice(t.as_bytes());
                    }
                    other => other.write_to(&mut ctx.rt.print_buf),
                }
            }
            ctx.stack.truncate(start);
        }
        ctx.rt.print_buf.extend_from_slice(&ctx.rt.ors_bytes);
    } else {
        // ── Redirect / capture path: build String (I/O dominates, alloc is fine) ──
        let ofs = String::from_utf8_lossy(&ctx.rt.ofs_bytes).into_owned();
        let ors = String::from_utf8_lossy(&ctx.rt.ors_bytes).into_owned();

        let line = if argc == 0 {
            ctx.rt.record.clone()
        } else {
            let start = ctx.stack.len() - argc;
            let mut parts = Vec::with_capacity(argc);
            for v in ctx.stack.drain(start..) {
                v.reject_if_array_scalar()?;
                parts.push(match v {
                    Value::Num(n) => ctx.rt.num_to_string_ofmt(n),
                    Value::Mpfr(f) => ctx.rt.mpfr_to_string_ofmt(&f),
                    other => other.as_str(),
                });
            }
            parts.join(&ofs).into()
        };
        let chunk = format!("{line}{ors}");
        emit_with_redir(ctx, chunk.as_bytes(), redir, redir_path.as_deref())?;
    }
    Ok(())
}

/// gawk `redirect_string`'s fatal for a redirection whose target expression is the
/// null string: `print > ""`, `getline < ""`, `"" | getline` and the rest.
fn null_redirect_target(op: &str) -> Error {
    Error::Runtime(format!(
        "expression for `{op}' redirection has null string value"
    ))
}

fn emit_with_redir(
    ctx: &mut VmCtx<'_>,
    data: &[u8],
    redir: RedirKind,
    path: Option<&str>,
) -> Result<()> {
    // gawk `redirect_string`: an empty target is fatal before anything is
    // opened or written.
    if path == Some("") {
        let op = match redir {
            RedirKind::Overwrite => ">",
            RedirKind::Append => ">>",
            RedirKind::Pipe => "|",
            RedirKind::Coproc => "|&",
            RedirKind::Stdout => "",
        };
        return Err(null_redirect_target(op));
    }
    match redir {
        RedirKind::Stdout => ctx.emit_print(data),
        RedirKind::Overwrite => ctx.rt.write_output_line(path.unwrap(), data, false)?,
        RedirKind::Append => ctx.rt.write_output_line(path.unwrap(), data, true)?,
        RedirKind::Pipe => ctx.rt.write_pipe_line(path.unwrap(), data)?,
        RedirKind::Coproc => ctx.rt.write_coproc_line(path.unwrap(), data)?,
    }
    Ok(())
}

fn sprintf_simple(
    fmt: &str,
    vals: &[Value],
    dec: char,
    thousands_sep: Option<char>,
    rt: &Runtime,
) -> Result<Value> {
    let mpfr = rt.bignum.then(|| (rt.mpfr_prec_bits(), rt.mpfr_round()));
    // gawk parity: `%s` of a numeric argument stringifies via CONVFMT
    // (e.g. `CONVFMT="%.3f"; printf "%s", 3.14159` → `"3.142"`).
    let convfmt = rt
        .get_global_var("CONVFMT")
        .map(|v| v.as_str())
        .unwrap_or_else(|| "%.6g".to_string());
    // `StrLit`, not `Str`: a computed string is **not** a POSIX numeric string.
    // `sprintf("%s","06") == 6` is 0 in gawk, mawk and one-true-awk; returning
    // `Str` made awkrs compare it numerically and answer 1.
    format::awk_sprintf_with_convfmt(fmt, vals, dec, thousands_sep, mpfr, &convfmt)
        .map(Value::StrLit)
        .map_err(Error::Runtime)
}

// ── Getline ─────────────────────────────────────────────────────────────────

/// Where a `getline` with a target puts the line: the field index or array
/// subscript was evaluated before the read and is popped first.
enum GetlineLvalue {
    Record,
    Var(String),
    Slot(usize),
    Field(i32),
    Elem(String, String),
}

fn pop_getline_lvalue(ctx: &mut VmCtx<'_>, target: SubTarget) -> Result<GetlineLvalue> {
    Ok(match target {
        SubTarget::Record => GetlineLvalue::Record,
        SubTarget::Var(idx) => GetlineLvalue::Var(ctx.str_ref(idx).to_string()),
        SubTarget::SlotVar(slot) => GetlineLvalue::Slot(slot as usize),
        SubTarget::Field => GetlineLvalue::Field(ctx.pop().as_number() as i32),
        SubTarget::Index(arr) => {
            let key_val = ctx.pop();
            let key = ctx.rt.value_to_array_key(&key_val);
            let name = ctx.str_ref(arr).to_string();
            check_array_target(ctx, &name)?;
            GetlineLvalue::Elem(name, key)
        }
    })
}

fn apply_getline_line(
    ctx: &mut VmCtx<'_>,
    target: &GetlineLvalue,
    source: GetlineSource,
    line: Option<AwkStr>,
) -> Result<()> {
    let Some(l) = line else {
        // Naming an element as the target creates it even when nothing is
        // read, as in gawk: `getline a[1] < "/dev/null"` leaves `1 in a`.
        // A scalar target is referenced all the same: an untyped variable
        // becomes "unassigned" (`typeof`), as after any other use.
        match target {
            GetlineLvalue::Elem(name, key) => {
                ctx.array_elem_get_vivify_bytes(name, key.as_bytes());
            }
            GetlineLvalue::Var(name) => ctx.touch_global_scalar(name),
            GetlineLvalue::Slot(slot) => ctx.rt.touch_slot(*slot),
            GetlineLvalue::Record | GetlineLvalue::Field(_) => {}
        }
        return Ok(());
    };
    // NR and FNR count the record before it is stored, as in gawk's
    // `do_getline`, so `getline NR` leaves NR holding the line.
    if matches!(source, GetlineSource::Primary) {
        ctx.rt.nr += 1.0;
        ctx.rt.fnr += 1.0;
    }
    // Every reader hands back a finished record: the `RS` separator is
    // already gone, and under the default `RS` that is the trailing newline
    // and nothing else. This used to trim `['\n', '\r']` here instead, which
    // ate the `\r` of a CRLF line — so `getline l < "crlf.txt"` reported
    // `length(l) == 1` where gawk, mawk, one-true-awk and awkrs's own main
    // record loop all report 2.
    match target {
        // getline var — read into variable only, do NOT touch $0/fields/NF.
        GetlineLvalue::Var(name) => ctx.set_var(name, Value::Str(l))?,
        GetlineLvalue::Slot(slot) => {
            ctx.rt.slots[*slot] = Value::Str(l);
            ctx.rt.touch_slot(*slot);
        }
        // Input is user data, so a field or element read this way is a
        // numeric string when it looks like a number.
        GetlineLvalue::Field(i) => ctx.rt.set_field_strnum(*i, l.as_bytes(), true)?,
        GetlineLvalue::Elem(name, key) => ctx.array_elem_set(name, key.clone(), Value::Str(l)),
        GetlineLvalue::Record => {
            // getline (no var) — update $0 and re-split fields, then update NF.
            let fs = ctx
                .rt
                .vars
                .get("FS")
                .map(|v| v.as_str())
                .unwrap_or_else(|| " ".into());
            ctx.rt.set_field_sep_split(&fs, l.as_bytes());
            ctx.rt.ensure_fields_split();
            let nf = ctx.rt.nf() as f64;
            ctx.rt.vars.insert("NF".into(), Value::Num(nf));
        }
    }
    Ok(())
}

/// Plain `getline` on the main input. Moving from one input file to the next
/// runs gawk's `ENDFILE` rules for the file just finished and `BEGINFILE` for
/// the one opened, and opening the first file from `BEGIN` runs `BEGINFILE`,
/// as in gawk. Reaching the end of the last file runs its `ENDFILE` too, and
/// [`Runtime::endfile_ran`] keeps the record loop from running it again.
fn read_primary_with_file_rules(ctx: &mut VmCtx<'_>) -> Result<Option<AwkStr>> {
    if ctx.cp.beginfile_chunks.is_empty() && ctx.cp.endfile_chunks.is_empty() {
        return ctx.rt.read_line_primary();
    }
    if ctx.rt.input_reader.is_none() {
        if ctx.rt.primary_input_done {
            return Ok(None);
        }
        match crate::open_next_primary_operand(ctx.rt)? {
            crate::OperandOpen::Exhausted => {
                // No file operand: standard input, whose `BEGINFILE` the record
                // loop would otherwise run.
                crate::attach_stdin_primary(ctx.rt);
                ctx.rt.beginfile_ran = true;
                start_primary_operand(ctx, None)?;
            }
            crate::OperandOpen::Opened => start_primary_operand(ctx, None)?,
            crate::OperandOpen::Failed(path, err) => {
                start_primary_operand(ctx, Some((path, err)))?;
            }
        }
    }
    loop {
        if let Some(line) = ctx.rt.read_line_primary_current()? {
            return Ok(Some(line));
        }
        if !ctx.rt.endfile_ran {
            ctx.rt.endfile_ran = true;
            vm_run_endfile(ctx.cp, ctx.rt)?;
        }
        if !crate::has_remaining_input_file(ctx.rt) {
            return Ok(None);
        }
        let failed = match crate::open_next_primary_operand(ctx.rt)? {
            crate::OperandOpen::Exhausted => return Ok(None),
            crate::OperandOpen::Opened => None,
            crate::OperandOpen::Failed(path, err) => Some((path, err)),
        };
        ctx.rt.endfile_ran = false;
        start_primary_operand(ctx, failed)?;
    }
}

/// Run `BEGINFILE` for the operand plain `getline` just reached. `nextfile`
/// there closes it unread, and the caller's loop then runs its `ENDFILE`. An
/// operand that did not open (`failed`) runs no `ENDFILE`; unless `BEGINFILE`
/// skipped it with `nextfile`, it is then skipped with a warning (a directory)
/// or fatal — gawk's `after_beginfile`.
fn start_primary_operand(
    ctx: &mut VmCtx<'_>,
    failed: Option<(std::path::PathBuf, std::io::Error)>,
) -> Result<()> {
    let skip = vm_run_beginfile(ctx.cp, ctx.rt)?;
    match failed {
        None if skip => ctx.rt.detach_input_reader(),
        None => {}
        Some((path, err)) => {
            ctx.rt.endfile_ran = true;
            ctx.rt.detach_input_reader();
            if !skip {
                crate::skip_unopened_operand(ctx.rt, path, err)?;
            }
        }
    }
    Ok(())
}

fn exec_getline(
    ctx: &mut VmCtx<'_>,
    target: SubTarget,
    source: GetlineSource,
    push_result: bool,
) -> Result<()> {
    let lvalue = pop_getline_lvalue(ctx, target)?;
    let file_path = match source {
        // The redirect operand names a file or command as a *string*, so a
        // numeric one converts through CONVFMT: `CONVFMT="%.2f"; x=1.23456;
        // getline l < x` reads the file `1.23` in all three references, where
        // awkrs used to look for `1.23456` and return -1.
        GetlineSource::File | GetlineSource::Coproc | GetlineSource::Pipe => {
            let v = ctx.pop();
            Some(ctx.rt.value_to_str_convfmt(&v).into_owned())
        }
        GetlineSource::Primary => None,
    };
    if file_path.as_deref() == Some("") {
        return Err(null_redirect_target(match source {
            GetlineSource::File => "<",
            GetlineSource::Pipe => "|",
            _ => "|&",
        }));
    }

    let input_key = match source {
        GetlineSource::Primary => ctx.rt.primary_input_procinfo_key(),
        GetlineSource::File | GetlineSource::Coproc | GetlineSource::Pipe => {
            file_path.as_ref().expect("getline path").clone()
        }
    };

    let line_res = match source {
        GetlineSource::Primary => read_primary_with_file_rules(ctx),
        GetlineSource::File => ctx.rt.read_line_file(file_path.as_ref().unwrap().as_str()),
        GetlineSource::Coproc => ctx
            .rt
            .read_line_coproc(file_path.as_ref().unwrap().as_str()),
        GetlineSource::Pipe => ctx.rt.read_line_pipe(file_path.as_ref().unwrap().as_str()),
    };

    match line_res {
        Ok(line) => {
            let has = line.is_some();
            apply_getline_line(ctx, &lvalue, source, line)?;
            if push_result {
                ctx.push(Value::Num(if has { 1.0 } else { 0.0 }));
            }
            Ok(())
        }
        Err(e) => {
            // Sandbox violations are fatal — they should not be quietly mapped
            // to a getline `-1` result (gawk also makes `--sandbox` redirection
            // fatal). Propagate so the program aborts like gawk.
            if matches!(&e, Error::Runtime(msg) if msg.starts_with("sandbox:")) {
                return Err(e);
            }
            // An input-file operand plain `getline` advanced to but could not
            // open is the same fatal the record loop raises for it (gawk:
            // "cannot open file ... for reading", exit 2) — not a `-1`.
            if matches!(source, GetlineSource::Primary) && matches!(&e, Error::InputFile(..)) {
                return Err(e);
            }
            apply_getline_line(ctx, &lvalue, source, None)?;
            let _code = ctx.rt.getline_error_code_for_key(&e, &input_key);
            if push_result {
                ctx.push(Value::Num(_code));
                Ok(())
            } else {
                // gawk parity: statement-form `getline var < file` for a
                // missing/unreadable file silently sets ERRNO and continues —
                // it does NOT abort the program. The expression form already
                // returns the -1/-2 code; this branch makes the statement form
                // behave the same way.
                Ok(())
            }
        }
    }
}

// ── Sub / Gsub ──────────────────────────────────────────────────────────────

/// Shared by the interpreter and JIT (`MIXED_SUB_*` / `MIXED_GSUB_*`).
pub(crate) fn exec_sub_from_values(
    ctx: &mut VmCtx<'_>,
    target: SubTarget,
    is_global: bool,
    re_v: Value,
    repl_v: Value,
    extra_key: Option<String>,
    extra_field_idx: Option<i32>,
) -> Result<f64> {
    // Regex, replacement text and target all reach `sub`/`gsub` as *strings*, so
    // each converts through CONVFMT. Every one of the three was previously read
    // at full f64 precision, which showed up as `CONVFMT="%.2f"; x=1.23456;
    // gsub(/3/,"9",x)` leaving `1.29456` where all three references leave `1.29`.
    // All three reach `sub`/`gsub` as byte strings: the engine matches over
    // bytes, so a pattern, a replacement or a target holding one that is not
    // part of valid UTF-8 has to survive the trip.
    let repl = ctx.rt.value_to_bytes_convfmt(&repl_v).into_owned();
    let re = ctx.rt.value_to_bytes_convfmt(&re_v).into_owned();

    // gawk / mawk / one-true-awk all leave the target **completely untouched**
    // when nothing matched: `BEGIN{ sub(/x/,"y",z); print (z==0) }` still prints
    // 1 because `z` is still uninitialized, and `x=1; sub(/z/,"y",x)` leaves `x`
    // a number. awkrs used to store the (unchanged) string back unconditionally,
    // which turned an `Uninit` into `Str("")` — a strnum→string demotion that
    // silently flipped `z == 0` from 1 to 0. Every write-back below is therefore
    // gated on `n > 0`.
    let count = match target {
        SubTarget::Record => {
            if is_global {
                builtins::gsub(ctx.rt, re.as_ref(), repl.as_ref(), None)?
            } else {
                builtins::sub_fn(ctx.rt, re.as_ref(), repl.as_ref(), None)?
            }
        }
        SubTarget::Var(name_idx) => {
            let name = ctx.str_ref(name_idx).to_string();
            // Taken by value so the borrow of `ctx` ends before `ctx.rt` is read
            // for CONVFMT. Matching on the owned value also keeps the string
            // case to a single move rather than a clone.
            let cur = ctx.var_value_cow(&name).into_owned();
            let mut s = match cur {
                Value::Num(n) => AwkStr::from(ctx.rt.num_to_string_convfmt(n)),
                Value::Mpfr(ref f) => AwkStr::from(ctx.rt.mpfr_to_string_convfmt(f)),
                Value::Str(t) | Value::StrLit(t) | Value::Regexp(t) => t,
                _ => AwkStr::new(),
            };
            let n = if is_global {
                builtins::gsub(ctx.rt, re.as_ref(), repl.as_ref(), Some(&mut s))?
            } else {
                builtins::sub_fn(ctx.rt, re.as_ref(), repl.as_ref(), Some(&mut s))?
            };
            if n > 0.0 {
                ctx.set_var(&name, Value::Str(s))?;
            } else {
                // Still referenced: an untyped target becomes "unassigned".
                ctx.touch_global_scalar(&name);
            }
            n
        }
        SubTarget::SlotVar(slot) => {
            // Read from rt.slots (the authoritative bytecode store) rather than
            // jit_slot_buf. After a JIT chunk runs and a subsequent bytecode
            // chunk does `raw = "abc"` via Op::SetSlot, rt.slots is updated but
            // jit_slot_buf still holds the stale (often Uninit) value from
            // chunk-entry prep. Reading via slot_value_live_for_jit would then
            // decode Uninit and run sub on an empty string, silently zeroing
            // out the variable.
            let mut s = AwkStr::from_vec(
                ctx.rt
                    .value_to_bytes_convfmt(&ctx.rt.slots[slot as usize])
                    .into_owned(),
            );
            let n = if is_global {
                builtins::gsub(ctx.rt, re.as_ref(), repl.as_ref(), Some(&mut s))?
            } else {
                builtins::sub_fn(ctx.rt, re.as_ref(), repl.as_ref(), Some(&mut s))?
            };
            if n > 0.0 {
                ctx.rt.slots[slot as usize] = Value::Str(s);
            }
            ctx.rt.touch_slot(slot as usize);
            n
        }
        SubTarget::Field => {
            let i = extra_field_idx.expect("field index for SubTarget::Field");
            let fv = ctx.rt.field(i)?;
            let mut s = AwkStr::from_vec(ctx.rt.value_to_bytes_convfmt(&fv).into_owned());
            let n = if is_global {
                builtins::gsub(ctx.rt, re.as_ref(), repl.as_ref(), Some(&mut s))?
            } else {
                builtins::sub_fn(ctx.rt, re.as_ref(), repl.as_ref(), Some(&mut s))?
            };
            if n > 0.0 {
                // The rewritten text is a computed string, so the field stops
                // being a numeric string — `gsub(/2/, "2")` on a record of `42`
                // makes `$0 < 7` a string compare in all three references.
                ctx.rt.set_field_strnum(i, &s, false)?;
            }
            n
        }
        SubTarget::Index(arr_idx) => {
            let key = extra_key.expect("key for SubTarget::Index");
            let arr_name = ctx.str_ref(arr_idx).to_string();
            let mut s = {
                let v = ctx.array_elem_get(&arr_name, &key);
                AwkStr::from_vec(ctx.rt.value_to_bytes_convfmt(&v).into_owned())
            };
            let n = if is_global {
                builtins::gsub(ctx.rt, re.as_ref(), repl.as_ref(), Some(&mut s))?
            } else {
                builtins::sub_fn(ctx.rt, re.as_ref(), repl.as_ref(), Some(&mut s))?
            };
            if n > 0.0 {
                ctx.array_elem_set(&arr_name, key, Value::Str(s));
            } else if arr_name != "SYMTAB" {
                // The element is referenced even when nothing matched: gawk
                // creates it, "unassigned", so `length` and `in` see it.
                ctx.array_elem_get_vivify_bytes(&arr_name, key.as_bytes());
            }
            n
        }
    };
    Ok(count)
}

fn exec_sub(ctx: &mut VmCtx<'_>, target: SubTarget, is_global: bool) -> Result<()> {
    // Stack state depends on target:
    // Record:    [re, repl]
    // Var:       [re, repl]
    // Field:     [re, repl, field_idx]
    // Index:     [re, repl, key]
    let (extra_key, extra_field_idx) = match target {
        SubTarget::Index(_) => (Some(ctx.pop().as_str()), None),
        SubTarget::Field => (None, Some(ctx.pop().as_number() as i32)),
        _ => (None, None),
    };
    let repl_v = ctx.pop();
    let re_v = ctx.pop();
    let count = exec_sub_from_values(
        ctx,
        target,
        is_global,
        re_v,
        repl_v,
        extra_key,
        extra_field_idx,
    )?;
    ctx.push(Value::Num(count));
    Ok(())
}

// gawk arrays of arrays (implemented in vm_subarray.rs).
#[path = "vm_subarray.rs"]
mod vm_subarray;
use vm_subarray::decode_elem_ref;
pub(crate) use vm_subarray::ELEM_REF_MARKER;

// ── Builtin calls (implemented in vm_builtins.rs) ────────────────────────────
#[path = "vm_builtins.rs"]
mod vm_builtins;
use vm_builtins::{
    exec_call_builtin, exec_call_user_inner, sort_keys_by_user_fn, sort_keys_with_custom_cmp,
    sort_pairs_with_custom_cmp,
};

/// Pop the AOP call frame and unset the `INTERCEPT_*` / `__intercept_proceed`
/// context globals. Runs on every exit path of [`run_user_intercepts`].
fn intercept_cleanup(ctx: &mut VmCtx<'_>) {
    ctx.rt.intercept_call_stack.pop();
    for k in [
        "INTERCEPT_NAME",
        "INTERCEPT_ARGS",
        "INTERCEPT_CMD",
        "INTERCEPT_MS",
        "INTERCEPT_US",
        "__intercept_proceed",
    ] {
        ctx.rt.vars.remove(k);
    }
}

/// Fire AOP intercepts for a user-function call. Ported from zshrs
/// `run_intercepts`, adapted to awk's value-returning function join point.
///
/// Returns `Ok(None)` when nothing matched, or only *before* advice matched (the
/// original then runs via normal dispatch). Returns `Ok(Some(value))` when an
/// *around* advice handled the call (its `intercept_proceed()` result, or `Uninit`
/// if it suppressed the original) or when *after* advice required us to run the
/// original ourselves. `INTERCEPT_NAME`/`INTERCEPT_ARGS`/`INTERCEPT_CMD` are exposed
/// to advice for the whole span; `INTERCEPT_MS`/`INTERCEPT_US` are set before *after*
/// advice runs. awkrs/zshrs-original extension.
fn run_user_intercepts(ctx: &mut VmCtx<'_>, name: &str, args: &[Value]) -> Result<Option<Value>> {
    use crate::intercepts::{intercept_matches, AdviceKind, InterceptCall};

    let args_joined = args
        .iter()
        .map(|v| v.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let full = if args_joined.is_empty() {
        name.to_string()
    } else {
        format!("{name} {args_joined}")
    };

    // Clone the matching intercepts (cheap: `Arc` program refcount bumps) so the
    // live `rt.intercepts` stays intact — a function called from inside advice
    // still sees its own intercepts (re-entrancy).
    let matching: Vec<crate::intercepts::Intercept> = ctx
        .rt
        .intercepts
        .iter()
        .filter(|i| intercept_matches(&i.pattern, name, &full))
        .cloned()
        .collect();
    if matching.is_empty() {
        return Ok(None);
    }

    // Expose AOP context to advice (HashMap-backed via SPECIAL_VARS).
    ctx.rt
        .vars
        .insert("INTERCEPT_NAME".into(), Value::Str(name.to_string().into()));
    ctx.rt
        .vars
        .insert("INTERCEPT_ARGS".into(), Value::Str(args_joined.into()));
    ctx.rt
        .vars
        .insert("INTERCEPT_CMD".into(), Value::Str(full.into()));

    ctx.rt.intercept_call_stack.push(InterceptCall {
        name: name.to_string(),
        args: args.to_vec(),
        proceeded: false,
        result: Value::Uninit,
    });

    // Before advice always runs.
    for adv in matching
        .iter()
        .filter(|i| matches!(i.kind, AdviceKind::Before))
    {
        if let Err(e) = run_advice_program(ctx, &adv.program) {
            intercept_cleanup(ctx);
            return Err(e);
        }
    }

    let around = matching
        .iter()
        .find(|i| matches!(i.kind, AdviceKind::Around));
    let has_after = matching.iter().any(|i| matches!(i.kind, AdviceKind::After));

    let t0 = std::time::Instant::now();
    let final_value = if let Some(adv) = around {
        // Around: run advice; it calls `intercept_proceed()` to run the original.
        ctx.rt
            .vars
            .insert("__intercept_proceed".into(), Value::Str("0".into()));
        if let Err(e) = run_advice_program(ctx, &adv.program) {
            intercept_cleanup(ctx);
            return Err(e);
        }
        // The original's result was captured on the AOP frame by
        // `intercept_proceed`; `Uninit` (awk empty) if the advice suppressed it.
        ctx.rt
            .intercept_call_stack
            .last()
            .map(|c| c.result.clone())
            .unwrap_or(Value::Uninit)
    } else if has_after {
        // No around, but after advice needs the original run first.
        match exec_call_user_inner(ctx, name, args.to_vec()) {
            Ok(v) => v,
            Err(e) => {
                intercept_cleanup(ctx);
                return Err(e);
            }
        }
    } else {
        // Only before advice fired — let normal dispatch run the original.
        intercept_cleanup(ctx);
        return Ok(None);
    };
    let elapsed = t0.elapsed();

    let ms = elapsed.as_secs_f64() * 1000.0;
    ctx.rt
        .vars
        .insert("INTERCEPT_MS".into(), Value::Str(format!("{ms:.3}").into()));
    ctx.rt.vars.insert(
        "INTERCEPT_US".into(),
        Value::Str(format!("{:.0}", ms * 1000.0).into()),
    );

    for adv in matching
        .iter()
        .filter(|i| matches!(i.kind, AdviceKind::After))
    {
        if let Err(e) = run_advice_program(ctx, &adv.program) {
            intercept_cleanup(ctx);
            return Err(e);
        }
    }

    intercept_cleanup(ctx);
    Ok(Some(final_value))
}

/// Execute a compiled advice program's `BEGIN` chunk(s) against the live runtime,
/// in a fresh sub-context (global scope — advice is not inside the join point's
/// call frame). No fork. Ported alongside zshrs `execute_advice`.
fn run_advice_program(ctx: &mut VmCtx<'_>, prog: &CompiledProgram) -> Result<()> {
    // The advice program's slot map extends the base program's; make sure the
    // shared `slots` Vec covers any advice-only scalars.
    if ctx.rt.slots.len() < prog.slot_count as usize {
        ctx.rt.slots.resize(prog.slot_count as usize, Value::Uninit);
    }
    let mut sub = VmCtx::new(prog, &mut *ctx.rt);
    let mut result = Ok(());
    for chunk in &prog.begin_chunks {
        match execute(chunk, &mut sub) {
            Ok(VmSignal::Normal) | Ok(VmSignal::Return(_)) => {}
            Ok(VmSignal::Next) | Ok(VmSignal::NextFile) => {
                // `next`/`nextfile` are meaningless in advice; ignore.
            }
            Ok(VmSignal::ExitPending) => {
                let code = sub.rt.exit_code;
                result = Err(Error::Exit(code));
                break;
            }
            Err(e) => {
                result = Err(e);
                break;
            }
        }
    }
    sub.recycle();
    result
}

/// The left operand of a concatenation as an owned `String`, reusing the
/// operand's own allocation when it already holds one. Numbers stringify
/// through `CONVFMT`; an array (rejected before reaching here) and an unset
/// value are both empty.
/// The left operand of a concatenation, as the buffer the right one appends to.
///
/// Takes the `AwkStr` by value so `a = a b` reuses the existing allocation, and
/// keeps its bytes exactly — a concatenation must not be able to lose a byte
/// that neither operand's own path would have lost. Numbers render through
/// `CONVFMT`, whose output is always ASCII.
fn concat_take_left(rt: &Runtime, v: Value) -> AwkStr {
    match v {
        Value::Str(s) | Value::StrLit(s) | Value::Regexp(s) => s,
        Value::Num(n) => rt.num_to_string_convfmt(n).into(),
        Value::Mpfr(f) => rt.mpfr_to_string_convfmt(&f).into(),
        Value::Uninit | Value::Array(_) => AwkStr::new(),
    }
}

/// Append the right operand of a concatenation to `s`, with the same
/// `CONVFMT` rule [`concat_take_left`] applies to the left one.
fn concat_push_right(rt: &Runtime, s: &mut AwkStr, v: Value) {
    match v {
        Value::Str(ref t) | Value::StrLit(ref t) | Value::Regexp(ref t) => s.push_awkstr(t),
        Value::Num(n) => {
            // `push_num_convfmt` writes into a `String`; the digits it produces
            // are ASCII, so going through one costs nothing in fidelity.
            let mut tmp = String::new();
            rt.push_num_convfmt(&mut tmp, n);
            s.push_str(&tmp);
        }
        Value::Mpfr(f) => s.push_str(&rt.mpfr_to_string_convfmt(&f)),
        Value::Uninit | Value::Array(_) => {}
    }
}

fn exec_call_user(ctx: &mut VmCtx<'_>, name: &str, argc: u16) -> Result<()> {
    let argc = argc as usize;
    let start = ctx.stack.len() - argc;
    let vals: Vec<Value> = ctx.stack.drain(start..).collect();
    // AOP join point: fire before/after/around advice registered for this
    // function. `Some` means an around advice (or the after-advice path) fully
    // handled the call; `None` falls through to normal dispatch (matches the
    // zshrs `run_intercepts` contract).
    if !ctx.rt.intercepts.is_empty() {
        if let Some(v) = run_user_intercepts(ctx, name, &vals)? {
            ctx.push(v);
            return Ok(());
        }
    }
    let result = exec_call_user_inner(ctx, name, vals)?;
    ctx.push(result);
    Ok(())
}

/// Call a user function with the stack laid out as for
/// [`Op::CallUserBindArrays`], binding each parameter whose argument names an
/// array to that array.
fn exec_call_user_bind_arrays(ctx: &mut VmCtx<'_>, name: &str, argc: u16) -> Result<()> {
    let (names, mut vals) = pop_by_ref_args(ctx, argc);
    let cp = ctx.cp;
    let params = match cp.functions.get(name) {
        Some(f) => f.params.as_slice(),
        None => return Err(Error::Runtime(format!("unknown function `{name}`"))),
    };
    let mut refs = Vec::new();
    for ((arg, val), param) in names.iter().zip(&mut vals).zip(params) {
        if let Some(home) = arg_home(ctx, arg, val) {
            *val = Value::Uninit;
            refs.push((param.clone(), home));
        }
    }
    // AOP join point (same as `exec_call_user`). Advice receives the argument
    // values, so arrays are copied for it, and it controls the invocation: a
    // change the callee makes does not reach the caller's array.
    if !ctx.rt.intercepts.is_empty() {
        let mut shown = vals.clone();
        for (param, home) in &refs {
            let i = params.iter().position(|p| p == param).expect("bound above");
            shown[i] = ctx.home_value(home).cloned().unwrap_or(Value::Uninit);
        }
        if let Some(v) = run_user_intercepts(ctx, name, &shown)? {
            ctx.push(v);
            return Ok(());
        }
    }
    let result = call_user_frame(ctx, name, vals, refs)?;
    ctx.push(result);
    Ok(())
}

/// `@name(args)`: a user function, else a builtin that takes values.
fn exec_call_indirect(ctx: &mut VmCtx<'_>, name: &str, argc: u16) -> Result<()> {
    if ctx.cp.functions.contains_key(name) {
        return exec_call_user_bind_arrays(ctx, name, argc);
    }
    let (names, mut vals) = pop_by_ref_args(ctx, argc);
    if let Some(r) = indirect_array_builtin(ctx, name, &names, &vals)? {
        ctx.push(r);
        return Ok(());
    }
    for (arg, val) in names.iter().zip(&mut vals) {
        if let Some(home) = arg_home(ctx, arg, val) {
            *val = ctx.home_value(&home).cloned().unwrap_or(Value::Uninit);
        }
    }
    ctx.stack.append(&mut vals);
    exec_call_builtin(ctx, name, argc)
}

/// `split(s, arr [, fs [, seps]])`; the arrays are given by name.
fn exec_split(
    ctx: &mut VmCtx<'_>,
    s: &Value,
    arr: &str,
    fs: Option<Value>,
    seps: Option<&str>,
) -> Result<f64> {
    // A regex *literal* separator (`split(s, a, /re/)`) is always a
    // regex; only a string separator goes through the FS shorthands
    // (" " = whitespace runs, single char = literal).
    let mut fs_is_regex = false;
    let has_fs = fs.is_some();
    let fs = if let Some(v) = fs {
        fs_is_regex = matches!(v, Value::Regexp(_));
        ctx.rt.value_to_str_convfmt(&v).into_owned()
    } else {
        ctx.rt
            .vars
            .get("FS")
            .map(|v| ctx.rt.value_to_str_convfmt(v).into_owned())
            .unwrap_or_else(|| " ".into())
    };
    // The subject goes in as bytes: an element of the target array
    // must hold exactly what the record held at that position.
    let s = ctx.rt.value_to_bytes_convfmt(s).into_owned();
    let (arr_bound, seps_bound) = ctx.bind_split_arrays("split", arr, seps)?;
    // All three references abort on a separator that is not a valid
    // ERE; awkrs used to split on it literally instead.
    crate::runtime::check_ere_separator(&fs).map_err(Error::Runtime)?;
    let ic = ctx.rt.ignore_case_flag();
    // gawk `do_split`: under `--csv`, `split(s, a)` with the default
    // separator parses `s` as a CSV record (`comma_parse_field`).
    let (parts, seps_vec) = if !has_fs && ctx.rt.csv_mode {
        let mut spans = Vec::new();
        (
            crate::runtime::split_csv_gawk_fields(&s, &mut spans),
            Vec::new(),
        )
    } else if fs.is_empty() && ctx.rt.characters_as_bytes {
        // Byte mode: every byte is a character, so each is a field.
        let parts: Vec<AwkStr> = s.iter().map(|b| AwkStr::from(&[*b][..])).collect();
        let seps = vec![AwkStr::new(); parts.len().saturating_sub(1)];
        (parts, seps)
    } else if fs_is_regex {
        crate::runtime::split_string_with_seps_regex(&s, &fs, ic)
    } else {
        crate::runtime::split_string_with_seps(&s, &fs, ic)
    };
    let n = parts.len();
    ctx.rt.split_into_array(&arr_bound, &parts);
    ctx.unbind_array_arg(arr, &arr_bound);
    if let (Some(name), Some(bound)) = (seps, seps_bound) {
        ctx.rt.split_into_array(&bound, &seps_vec);
        if !fs_is_regex && fs == " " {
            set_default_split_edge_seps(ctx.rt, &bound, &s, n);
        }
        ctx.unbind_array_arg(name, &bound);
    }
    Ok(n as f64)
}

/// `patsplit(s, arr [, fieldpat [, seps]])`; the arrays are given by name.
fn exec_patsplit(
    ctx: &mut VmCtx<'_>,
    s: &Value,
    arr: &str,
    fp: Option<Value>,
    seps: Option<&str>,
) -> Result<f64> {
    let fp = fp.map(|v| ctx.rt.value_to_str_convfmt(&v).into_owned());
    let s = ctx.rt.value_to_str_convfmt(s).into_owned();
    let (arr_bound, seps_bound) = ctx.bind_split_arrays("patsplit", arr, seps)?;
    let n = builtins::patsplit(ctx.rt, &s, &arr_bound, fp.as_deref(), seps_bound.as_deref())?;
    ctx.unbind_array_arg(arr, &arr_bound);
    if let (Some(name), Some(bound)) = (seps, seps_bound) {
        ctx.unbind_array_arg(name, &bound);
    }
    Ok(n)
}

/// `match(s, re [, arr])`; the array is given by name.
fn exec_match(ctx: &mut VmCtx<'_>, s: &Value, re: &Value, arr: Option<&str>) -> Result<f64> {
    let re = ctx.rt.value_to_str_convfmt(re).into_owned();
    let s = ctx.rt.value_to_bytes_convfmt(s).into_owned();
    let bound = match arr {
        Some(name) => Some(ctx.bind_array_arg(name, "match", "third")?),
        None => None,
    };
    let n = builtins::match_fn(ctx.rt, &s, &re, bound.as_deref())?;
    if let (Some(name), Some(bound)) = (arr, bound) {
        ctx.unbind_array_arg(name, &bound);
    }
    Ok(n)
}

/// `@name(args)` for the builtins that are compiled to their own opcodes: those
/// that store into an array, and `sub`/`gsub`, which when called indirectly
/// always work on `$0`. `None` for any other name.
fn indirect_array_builtin(
    ctx: &mut VmCtx<'_>,
    name: &str,
    names: &[Value],
    vals: &[Value],
) -> Result<Option<Value>> {
    let argc = vals.len();
    let arity = |ok: bool, msg: &str| match ok {
        true => Ok(()),
        false => Err(Error::Runtime(msg.to_string())),
    };
    // An array element (`@h("a b", x[1])`) has no name these helpers could use.
    let array = |i: usize| -> Result<Option<String>> {
        match names.get(i).map(|n| n.as_str_cow()) {
            None => Ok(None),
            Some(n) if n.is_empty() || n == ELEM_REF_MARKER => Err(Error::Runtime(format!(
                "{name}: argument {} of an indirect call is not an array variable",
                i + 1
            ))),
            Some(n) => Ok(Some(n.into_owned())),
        }
    };
    let n = match name {
        "split" | "patsplit" => {
            arity(
                (2..=4).contains(&argc),
                &format!("indirect call to {name} requires two to four arguments"),
            )?;
            let (arr, seps) = (array(1)?.expect("argc >= 2"), array(3)?);
            let fs = vals.get(2).cloned();
            if name == "split" {
                exec_split(ctx, &vals[0], &arr, fs, seps.as_deref())?
            } else {
                exec_patsplit(ctx, &vals[0], &arr, fs, seps.as_deref())?
            }
        }
        "match" => {
            arity(
                (2..=3).contains(&argc),
                "indirect call to match requires two or three arguments",
            )?;
            exec_match(ctx, &vals[0], &vals[1], array(2)?.as_deref())?
        }
        "asort" | "asorti" => {
            arity(
                (1..=3).contains(&argc),
                &format!("{argc} is invalid as number of arguments for {name}"),
            )?;
            let src = array(0)?.expect("argc >= 1");
            let how = vals.get(2).cloned();
            exec_asort(ctx, &src, array(1)?.as_deref(), how, name == "asort")?
        }
        "sub" | "gsub" => {
            arity(
                argc == 2,
                &format!("{name}: can be called indirectly only with two arguments"),
            )?;
            vals.iter().for_each(|v| ctx.push(v.clone()));
            exec_sub(ctx, SubTarget::Record, name == "gsub")?;
            return Ok(Some(ctx.pop()));
        }
        _ => return Ok(None),
    };
    Ok(Some(Value::Num(n)))
}

/// Pop the names and values of a by-reference call's arguments.
fn pop_by_ref_args(ctx: &mut VmCtx<'_>, argc: u16) -> (Vec<Value>, Vec<Value>) {
    let argc = argc as usize;
    let vals = ctx.stack.split_off(ctx.stack.len() - argc);
    let names = ctx.stack.split_off(ctx.stack.len() - argc);
    (names, vals)
}

/// Where the argument `arg` (a variable name, [`ELEM_REF_MARKER`] or empty)
/// with the pushed value `val` lives when it is, or may become, an array.
fn arg_home(ctx: &VmCtx<'_>, arg: &Value, val: &Value) -> Option<Home> {
    let arg = match arg {
        Value::Str(s) | Value::StrLit(s) => s.as_bytes(),
        _ => return None,
    };
    match val {
        Value::Uninit if !arg.is_empty() => ctx.home_of(std::str::from_utf8(arg).ok()?),
        Value::Array(r) if arg == ELEM_REF_MARKER.as_bytes() => {
            let (root, keys) = decode_elem_ref(r);
            let mut home = ctx.home_of(&root)?;
            home.path.extend(keys);
            Some(home)
        }
        _ => None,
    }
}

/// Debugger: note entry into user function `name`, recording the call depth and
/// a `(name, call-site line)` frame for `--dap`. No-op without a debugger, so
/// the normal call path pays only one `Option` check.
pub(crate) fn debugger_enter_sub(ctx: &mut VmCtx<'_>, name: &str) {
    if ctx.rt.debugger.is_none() {
        return;
    }
    let line = ctx.rt.cur_line as usize;
    if let Some(d) = ctx.rt.debugger.as_mut() {
        d.enter_sub(name);
        // Function breakpoint: arm step mode so the first line inside the
        // function stops.
        if d.should_stop_at_sub(name) {
            d.set_step_mode(true);
        }
    }
    ctx.rt.debug_call_stack.push((name.to_string(), line));
}

/// Debugger: note return from a user function. Pairs with [`debugger_enter_sub`].
pub(crate) fn debugger_leave_sub(ctx: &mut VmCtx<'_>) {
    if ctx.rt.debugger.is_none() {
        return;
    }
    if let Some(d) = ctx.rt.debugger.as_mut() {
        d.leave_sub();
    }
    ctx.rt.debug_call_stack.pop();
}

/// Host stack a user function call must find free, and the size of the segment
/// added when it does not. A call costs tens of KiB in an unoptimized build.
const STACK_RED_ZONE: usize = 512 * 1024;
const STACK_SEGMENT: usize = 16 * 1024 * 1024;

/// Run a user function: `vals` by position, and `refs` naming the parameters
/// bound to an array of the caller (`Uninit` in `vals`).
fn call_user_frame(
    ctx: &mut VmCtx<'_>,
    name: &str,
    mut vals: Vec<Value>,
    refs: Vec<(String, Home)>,
) -> Result<Value> {
    let func = ctx
        .cp
        .functions
        .get(name)
        .ok_or_else(|| Error::Runtime(format!("unknown function `{name}`")))?;

    if ctx.locals.len() >= crate::limits::MAX_USER_CALL_DEPTH {
        return Err(Error::Runtime(format!(
            "maximum user function call depth ({}) exceeded",
            crate::limits::MAX_USER_CALL_DEPTH
        )));
    }

    vals.resize(func.params.len(), Value::Uninit);
    let vars = func.params.iter().cloned().zip(vals).collect();
    debugger_enter_sub(ctx, name);
    ctx.locals.push(Frame { vars, refs });
    let was_fn = std::mem::replace(&mut ctx.in_function, true);

    // A call nests on the host stack, which is continued on the heap when it
    // runs low, so that the depth cap is what ends a runaway recursion.
    let signal = stacker::maybe_grow(STACK_RED_ZONE, STACK_SEGMENT, || execute(&func.body, ctx));

    ctx.locals.pop();
    ctx.in_function = was_fn;
    debugger_leave_sub(ctx);
    match signal? {
        VmSignal::Normal => Ok(Value::Uninit),
        VmSignal::Return(v) => Ok(v),
        VmSignal::Next => Err(Error::Next),
        VmSignal::NextFile => Err(Error::NextFile),
        VmSignal::ExitPending => Err(Error::Exit(ctx.rt.exit_code)),
    }
}

#[cfg(test)]
#[path = "vm_tests.rs"]
mod tests;
