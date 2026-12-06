// An event control may list several events and plain signals; any of them wakes the process.
module tb;
    event a, b;
    reg x = 0;
    integer n = 0;

    always @(a or b or x) n = n + 1;

    initial begin
        #1 -> a;
        #1 $vogls_assert_eq(n, 1);
        -> b;
        #1 $vogls_assert_eq(n, 2);
        x = 1;
        #1 $vogls_assert_eq(n, 3);
    end
endmodule
