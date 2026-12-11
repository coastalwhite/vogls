// Generate block instances are indexed by the value of the genvar, which can be sparse.
//
// IEEE Std 1364-2005 12.4.1
module leaf(input [1:0] a);
    wire [1:0] w = a;
endmodule

module tb;
    genvar i, j;

    // Dense, not starting at zero.
    for (i = 3; i < 6; i = i + 1) begin : dense
        wire [3:0] v = i;
    end

    // Sparse.
    for (i = 1; i < 16; i = i * 2) begin : sparse
        wire [3:0] v = i;
    end

    // Descending.
    for (i = 2; i >= -1; i = i - 1) begin : desc
        wire signed [3:0] v = i;
    end

    // Nested, with an array of instances inside.
    for (i = 0; i < 2; i = i + 1) begin : outer
        for (j = 5; j < 7; j = j + 1) begin : inner
            wire [3:0] v = 2 * i + j;
        end
        leaf u[1:0] (.a({i[0], 1'b1, i[0], 1'b0}));
    end

    initial begin
        #1;
        $vogls_assert_eq(dense[3].v, 4'd3);
        $vogls_assert_eq(dense[5].v, 4'd5);
        $vogls_assert_eq(sparse[1].v, 4'd1);
        $vogls_assert_eq(sparse[4].v, 4'd4);
        $vogls_assert_eq(sparse[8].v, 4'd8);
        $vogls_assert_eq(desc[2].v, 4'sd2);
        $vogls_assert_eq(desc[-1].v, -4'sd1);
        $vogls_assert_eq(outer[0].inner[5].v, 4'd5);
        $vogls_assert_eq(outer[1].inner[6].v, 4'd8);
        $vogls_assert_eq(outer[1].u[0].w, 2'b10);
        $vogls_assert_eq(outer[1].u[1].w, 2'b11);
        $vogls_assert_eq(outer[0].u[1].w, 2'b01);
    end
endmodule
