// Event arrays: triggering one element only wakes the waiters on that element, for both constant
// and dynamic trigger indices.
module tb;
    event ev [0:3];
    integer n0 = 0, n2 = 0;
    integer i;

    always @(ev[0]) n0 = n0 + 1;
    always @(ev[2]) n2 = n2 + 1;

    initial begin
        #1 -> ev[1];
        #1;
        $vogls_assert_eq(n0, 0);
        $vogls_assert_eq(n2, 0);

        -> ev[2];
        #1;
        $vogls_assert_eq(n0, 0);
        $vogls_assert_eq(n2, 1);

        -> ev[0];
        #1;
        $vogls_assert_eq(n0, 1);
        $vogls_assert_eq(n2, 1);

        i = 2;
        -> ev[i];
        #1;
        $vogls_assert_eq(n0, 1);
        $vogls_assert_eq(n2, 2);

        i = 3;
        -> ev[i];
        #1;
        $vogls_assert_eq(n0, 1);
        $vogls_assert_eq(n2, 2);
    end
endmodule
