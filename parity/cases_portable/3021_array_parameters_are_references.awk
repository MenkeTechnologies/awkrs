# An array argument is the caller's array, not a copy: the callee, the caller,
# the global name and a second parameter all see a change at once.
function both(a) {
    g["x"] = 1; print "x" in a
    a["y"] = 2; print "y" in g
    delete g["x"]; print "x" in a
}
function alias(a, b) { a[1] = "one"; print b[1]; b[2] = "two"; print a[2]; delete a[1]; print 1 in b }
function fill(a, n) { if (n) { a[n] = n; fill(a, n - 1) } }
function count(a,   k, n) { for (k in a) n++; return n + 0 }
function outer(   loc) { fill(loc, 5); print count(loc); inner(loc); print loc["in"] }
function inner(p) { mid(p); print p["in"] }
function mid(q) { q["in"] = "deep" }
function words(a) { split("x y z", a); print g[2]; sub(/x/, "Q", a[1]); print g[1] }
function swap(a, i, j,   t) { t = a[i]; a[i] = a[j]; a[j] = t }
function reverse(a, i, j) { while (i < j) swap(a, i++, j--) }
function unset(a) { return a + 0 }
function own(a) { a = 5; return a }
BEGIN {
    both(g); print count(g)
    h["made"] = 1; delete h["made"]; alias(h, h); print count(h)
    outer()
    words(g)
    fill(v, 6); reverse(v, 1, 6); print v[1], v[2], v[5], v[6]
    print unset(never), own(never), never + 0
    # Passing a large array costs the same as passing a small one.
    fill(big, 100)
    for (i = 0; i < 20000; i++) { big[i] = i; put(big, i) }
    print big[19999], count(big)
}
function put(a, i) { a[i] = a[i] + 1 }
