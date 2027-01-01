# gawk:2132 — empty matches, FPAT, patsplit, gensub and RT follow the same
# leftmost-longest rule, and a minimal quantifier (gawk 5.4) stays minimal.
BEGIN {
    print match("aab", "a+?"), RLENGTH
    print gensub(/a|ab|abc/, "<&>", "g", "abcabab")
    print patsplit("1.5e3 x 2", p, /[0-9]+|[0-9]+\.[0-9]+(e[0-9]+)?/), p[1], p[2]
    FPAT = "a|ab|abc"; $0 = "abcaba"; print NF, $1, $2, $3
    RS = "-|--+|[.][.]"
}
{ print NR, $0, "[" RT "]" }
