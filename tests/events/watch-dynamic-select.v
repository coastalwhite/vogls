// An event control with a dynamic select re-checks the selected value after every wake. Changes
// to unselected bits do not resume the process.
module tb;
    reg [3:0] d = 0;
    reg a = 0;
    integer i = 1;
    integer n = 0;

    initial forever begin
        @(posedge a or d[i]);
        n = n + 1;
    end

    initial begin
        #1 a = 1;
        #1 $vogls_assert_eq(n, 1);
        a = 0;
        #1 $vogls_assert_eq(n, 1);
        d[2] = 1;
        #1 $vogls_assert_eq(n, 1);
        d[1] = 1;
        #1 $vogls_assert_eq(n, 2);
        i = 2;
        #1 $vogls_assert_eq(n, 2);
        d[2] = 0;
        #1 $vogls_assert_eq(n, 3);
    end
endmodule
