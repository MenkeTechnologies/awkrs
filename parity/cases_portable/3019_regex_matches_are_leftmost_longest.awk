# Every awk takes the longest of the matches that start leftmost, whatever the
# order of the alternatives.
function m(s, re) { match(s, re); printf "%d %d\n", RSTART, RLENGTH }
BEGIN {
    m("xfoobar", "foo|foobar")
    m("ab", "a?(ab)?")
    m("abcabd", "(a|ab|abc)*d?")
    m("abcd", "(a|ab)(c|bcd)")
    # All matches end in the same letter; the leftmost one is not the one that
    # ends at its first occurrence.
    m("zacc", "([a-m].)?c")
    m("zabb", "[a-b]bb|b")
    s = "the cat sat on the catalog"
    n = gsub(/cat|catalog|cat sat/, "<&>", s); print n, s
    s = "foobarfoo"; sub(/foo|foobar/, "-", s); print s
    n = split("aABbABCc", p, /AB|ABC/); print n, p[1], p[2], p[3]
    FS = "=|=="; $0 = "k==v=w"; print NF, $2, $3
}
