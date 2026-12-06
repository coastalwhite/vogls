// `-> ev;` is a full statement: it consumes its own `;`, so it can sit in an if/else branch and
// in a begin/end block.
module tb;
    event ev;
    integer n = 0;
    reg c = 1;
    reg other = 0;

    always @ev n = n + 1;

    initial begin
        #1;
        if (c) -> ev; else other = 1;
        #1;
        $vogls_assert_eq(n, 1);
        $vogls_assert_eq(other, 0);

        c = 0;
        if (c) -> ev; else other = 1;
        #1;
        $vogls_assert_eq(n, 1);
        $vogls_assert_eq(other, 1);

        begin -> ev; end
        #1;
        $vogls_assert_eq(n, 2);
    end
endmodule
