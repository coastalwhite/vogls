// Hierarchical names that select an instance from an array of instances, e.g. `u[2].w`.
module leaf(input [1:0] a, output [1:0] y);
    wire [1:0] w = ~a;
    assign y = w;
endmodule

module sink(input [1:0] d, output [1:0] q);
    assign q = d;
endmodule

module tb;
    localparam P = 4;

    reg [5:0] a;
    wire [5:0] y;
    leaf u[4:2] (.a(a), .y(y));

    // As a port connection, with a parameter as index.
    wire [1:0] q;
    sink s (.d(u[P].w), .q(q));

    // In a continuous assignment.
    wire [1:0] c = u[3].w;

    // In an `always @*`, which must be sensitive to it.
    reg [1:0] comb;
    always @* comb = u[2].w;

    // With a genvar as index.
    genvar i;
    for (i = 2; i <= 4; i = i + 1) begin : g
        wire [1:0] v = u[i].w;
    end

    initial begin
        // The instance with the right-hand index gets the least-significant bits.
        a = 6'b10_01_00;
        #1;
        $vogls_assert_eq(u[2].w, 2'b11);
        $vogls_assert_eq(u[3].w, 2'b10);
        $vogls_assert_eq(u[4].w, 2'b01);
        $vogls_assert_eq(y, 6'b01_10_11);
        $vogls_assert_eq(q, 2'b01);
        $vogls_assert_eq(c, 2'b10);
        $vogls_assert_eq(comb, 2'b11);
        $vogls_assert_eq(g[2].v, 2'b11);
        $vogls_assert_eq(g[4].v, 2'b01);

        a = 6'b00_11_01;
        #1;
        $vogls_assert_eq(q, 2'b11);
        $vogls_assert_eq(c, 2'b00);
        $vogls_assert_eq(comb, 2'b10);
        $vogls_assert_eq(g[3].v, 2'b00);
    end
endmodule
