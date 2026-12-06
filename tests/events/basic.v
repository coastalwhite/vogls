module x();
    reg a = 0;
    event x;

    always @x a = ~a;

    initial begin
        #0
        $vogls_assert_eq(a, 0);

        -> x;
        #0
        $vogls_assert_eq(a, 1);

        -> x;
        #0
        $vogls_assert_eq(a, 0);

        -> x;
        #0
        $vogls_assert_eq(a, 1);
    end
endmodule
