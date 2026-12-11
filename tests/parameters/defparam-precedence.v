module leaf #(parameter A = 1, parameter B = 2, parameter C = A * 10)
(output [7:0] a, output [7:0] b, output [7:0] c);
    assign a = A;
    assign b = B;
    assign c = C;
endmodule

module top();
    wire [7:0] na, nb, nc;
    wire [7:0] oa, ob, oc;
    wire [7:0] da, db, dc;

    // A defparam takes precedence over the parameter value assignment of the instantiation.
    leaf #(.A(5), .B(6)) named (na, nb, nc);
    leaf #(5, 6)         ordered (oa, ob, oc);
    leaf                 dflt (da, db, dc);

    defparam named.A = 50;
    defparam ordered.B = 60, dflt.A = 7;

    initial begin
        #1
        $vogls_assert_eq(na, 8'd50);
        $vogls_assert_eq(nb, 8'd6);
        // A parameter that depends on an overridden parameter is recomputed.
        $vogls_assert_eq(nc, 8'd500 % 256);

        $vogls_assert_eq(oa, 8'd5);
        $vogls_assert_eq(ob, 8'd60);
        $vogls_assert_eq(oc, 8'd50);

        $vogls_assert_eq(da, 8'd7);
        $vogls_assert_eq(db, 8'd2);
        $vogls_assert_eq(dc, 8'd70);
    end
endmodule
