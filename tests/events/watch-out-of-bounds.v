// A constant select entirely outside the signal is a constant `x` and never wakes.
module tb;
    reg [7:0] x = 0;
    integer n = 0;

    initial forever begin
        @(x[100]);
        n = n + 1;
    end

    initial begin
        #1 x = 8'hff;
        #1 x = 8'h00;
        #1 $vogls_assert_eq(n, 0);
    end
endmodule
