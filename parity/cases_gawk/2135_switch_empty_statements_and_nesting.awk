# gawk:2135 — an empty statement may stand before the next `case`, as it does
# after a nested switch written `switch (x) { … };`.
function pick(x, y) {
    switch (x) {
    case "a": ; print "a falls"
    case "b":
        switch (y) { case 1: print "b1"; break; default: print "b?" };
    case /^c/: print "c";; break;
    case -1.50: ;
    case 2: { print "two" }; break
    default: ; print "default"
    }
}
BEGIN { pick("a", 1); pick("b", 2); pick("cat"); pick(-1.5); pick(2); pick(9) }
