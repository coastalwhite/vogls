module leaf #(parameter P = 0) (output [7:0] p);
    assign p = P;
endmodule

module mid #(parameter USE_BLK = 1) (output [7:0] deep, output [7:0] in_if, output [7:0] in_loop1, output [7:0] own);
    leaf v (deep);

    if (USE_BLK) begin : blk
        leaf v (in_if);
    end

    genvar i;
    for (i = 0; i < 2; i = i + 1) begin : g
        wire [7:0] p;
        leaf v (p);
    end
    assign in_loop1 = g[1].p;

    // A defparam inside a generate block into the hierarchy below it.
    if (1) begin : inner
        defparam v.P = 33;
        leaf v (own);
    end
endmodule

// The same defparam statement in two instances of its module targets two different instances.
module per_instance #(parameter K = 0) (output [7:0] p);
    defparam l.P = K + 1;
    leaf l (p);
endmodule

module top();
    wire [7:0] deep, in_if, in_loop1, own;
    wire [7:0] k1, k2;

    mid u (deep, in_if, in_loop1, own);

    // Two levels down, and into generate blocks that only exist after `u` is elaborated.
    defparam u.v.P = 11;
    defparam u.blk.v.P = 22;
    defparam u.g[1].v.P = 44;

    per_instance #(10) pi1 (k1);
    per_instance #(20) pi2 (k2);

    initial begin
        #1
        $vogls_assert_eq(deep, 8'd11);
        $vogls_assert_eq(in_if, 8'd22);
        $vogls_assert_eq(in_loop1, 8'd44);
        $vogls_assert_eq(u.g[0].p, 8'd0);
        $vogls_assert_eq(own, 8'd33);
        $vogls_assert_eq(k1, 8'd11);
        $vogls_assert_eq(k2, 8'd21);
    end
endmodule
