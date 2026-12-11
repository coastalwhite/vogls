module leaf #(parameter P = 0) (output [7:0] p);
    assign p = P;
endmodule

module inner (output [7:0] p);
    leaf u (p);
endmodule

module mid (output [7:0] from_root, output [7:0] from_self, output [7:0] own, output [7:0] child);
    leaf a (from_root);
    leaf b (from_self);
    leaf u (own);
    inner mid (child);

    // Paths that go up to the root or to this instance and back down.
    defparam top.m.a.P = 1;
    defparam m.b.P = 2;
    // A child with the name of this instance takes precedence, so this is `m.mid.u`, not `m.u`.
    defparam mid.u.P = 3;
endmodule

module top();
    wire [7:0] p;
    wire [7:0] from_root, from_self, own, child;
    leaf dut (p);
    mid m (from_root, from_self, own, child);

    // An absolute path that starts at the top-level module itself.
    defparam top.dut.P = 5;

    // A path through the index of the loop generate block that contains the defparam.
    genvar i;
    for (i = 0; i < 2; i = i + 1) begin : g
        wire [7:0] q;
        defparam top.g[i].l.P = i + 10;
        leaf l (q);
    end

    initial begin
        #1
        $vogls_assert_eq(p, 8'd5);
        $vogls_assert_eq(from_root, 8'd1);
        $vogls_assert_eq(from_self, 8'd2);
        $vogls_assert_eq(own, 8'd0);
        $vogls_assert_eq(child, 8'd3);
        $vogls_assert_eq(g[0].q, 8'd10);
        $vogls_assert_eq(g[1].q, 8'd11);
    end
endmodule
