// A constant part-select wakes on changes to any bit inside it, and only those.
module tb;
    reg [7:0] x = 0;
    integer n = 0;

    always @(x[5:2]) n = n + 1;

    initial begin
        #1 x[1] = 1;
        #1 $vogls_assert_eq(n, 0);
        x[6] = 1;
        #1 $vogls_assert_eq(n, 0);
        x[2] = 1;
        #1 $vogls_assert_eq(n, 1);
        x[5] = 1;
        #1 $vogls_assert_eq(n, 2);
    end
endmodule
