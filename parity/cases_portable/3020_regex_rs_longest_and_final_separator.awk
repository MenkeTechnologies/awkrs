# RS takes the longest separator too, and one that ends the input ends the last
# record rather than starting an empty one.
BEGIN { RS = "AB|ABC|\n" }
{ print NR ":" $0 }
END { print NR }
