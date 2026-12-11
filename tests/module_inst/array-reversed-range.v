// An array of instances with a reversed range. IEEE Std 1364-2005 7.1.5: each instance gets a
// part-select of the port expression, starting with the right-hand index.
module leaf(input [1:0] a, output [1:0] y);
    wire [1:0] w = a;
    assign y = ~a;
endmodule

module tb;
    reg [5:0] a;
    wire [5:0] y;
    leaf u[2:4] (.a(a), .y(y));

    initial begin
        a = 6'b10_01_00;
        #1;
        $vogls_assert_eq(u[4].w, 2'b00);
        $vogls_assert_eq(u[3].w, 2'b01);
        $vogls_assert_eq(u[2].w, 2'b10);
        $vogls_assert_eq(y, 6'b01_10_11);
    end
endmodule
