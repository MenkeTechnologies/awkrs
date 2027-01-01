# gawk:2133 — subarrays passed by reference, and indirect calls: a user
# function called through a name gets its arrays by reference too, and the
# builtins that store into an array can be called that way.
function add(a) { a["k"]["j"] = 1; a["n"] = 3 }
function two(a, b) { a["d"] = 1; print length(b) }
function set(a) { a["k"] = 7 }
function wrap(v) { set(v); print typeof(v) }
function twice(n) { return n * 2 }
BEGIN {
    x[1][2] = 0
    add(x[1]); print length(x[1]), x[1]["k"]["j"], x[1]["n"]
    add(x[5]); print isarray(x[5]), x[5]["n"]
    two(x[1], x[1]); two(x, x[1]); print length(x)
    wrap(); wrap(u); print typeof(u)
    h = "set"; @h(z); print z["k"]
    h = "twice"; print @h(4)
    h = "length"; print @h(z), @h("abcd")
    h = "isarray"; print @h(z), @h(4)
    h = "split"; n = @h("a:b:c", q, ":"); print n, q[1], q[3]
    n = @h("a1b22c", q, @/[0-9]+/, s); print n, q[3], s[2]
    h = "patsplit"; print @h("10 x 20", p, "[0-9]+"), p[2]
    h = "match"; print @h("foobar", "(o+)(b)", m), m[1], m[2]
    w["b"]; w["a"]
    h = "asorti"; print @h(w, d), d[1], d[2]
    h = "asort"; print @h(q), q[1]
    $0 = "aab"; h = "gsub"; print @h("a", "x"), $0
}
