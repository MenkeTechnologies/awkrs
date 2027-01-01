# gawk:2134 — recursion goes as deep as the data asks: a linked list walked by
# a recursive function, mutual recursion, and a deep call from an expression.
function len(i) { return i in next_of ? 1 + len(next_of[i]) : 0 }
function even(n) { return n == 0 ? 1 : odd(n - 1) }
function odd(n) { return n == 0 ? 0 : even(n - 1) }
function ack(m, n) { return m == 0 ? n + 1 : n == 0 ? ack(m - 1, 1) : ack(m - 1, ack(m, n - 1)) }
function push(a, n) { if (n) { a[n] = n; push(a, n - 1) } }
BEGIN {
    for (i = 0; i < 2000; i++) next_of[i] = i + 1
    print len(0), even(1001), odd(1001), ack(2, 200)
    push(stack, 1500); print length(stack), stack[1]
}
