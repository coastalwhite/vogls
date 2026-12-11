module port_list
#(parameter A = 1, parameter B = 2, C = 3)
(output [7:0] a, output [7:0] b, output [7:0] c);
    assign a = A;
    assign b = B;
    assign c = C;
endmodule

module body(output [7:0] a, output [7:0] b, output [7:0] l, output [7:0] c);
    parameter A = 1;
    localparam L = A + 100;
    parameter B = 2, C = 3;
    assign a = A;
    assign b = B;
    assign l = L;
    assign c = C;
endmodule

module top();
    parameter P = 7;

    wire [7:0] pa0, pb0, pc0;
    wire [7:0] pa1, pb1, pc1;
    wire [7:0] pa3, pb3, pc3;
    wire [7:0] ba1, bb1, bl1, bc1;
    wire [7:0] ba3, bb3, bl3, bc3;

    port_list              p0 (pa0, pb0, pc0);
    port_list #(10)        p1 (pa1, pb1, pc1);
    port_list #(10, P, P*2) p3 (pa3, pb3, pc3);

    body #(20)             b1 (ba1, bb1, bl1, bc1);
    body #(20, 21, 22)     b3 (ba3, bb3, bl3, bc3);

    initial begin
        #1
        $vogls_assert_eq(pa0, 8'd1);
        $vogls_assert_eq(pb0, 8'd2);
        $vogls_assert_eq(pc0, 8'd3);

        $vogls_assert_eq(pa1, 8'd10);
        $vogls_assert_eq(pb1, 8'd2);
        $vogls_assert_eq(pc1, 8'd3);

        $vogls_assert_eq(pa3, 8'd10);
        $vogls_assert_eq(pb3, 8'd7);
        $vogls_assert_eq(pc3, 8'd14);

        $vogls_assert_eq(ba1, 8'd20);
        $vogls_assert_eq(bb1, 8'd2);
        $vogls_assert_eq(bl1, 8'd120);
        $vogls_assert_eq(bc1, 8'd3);

        $vogls_assert_eq(ba3, 8'd20);
        $vogls_assert_eq(bb3, 8'd21);
        $vogls_assert_eq(bl3, 8'd120);
        $vogls_assert_eq(bc3, 8'd22);
    end
endmodule
