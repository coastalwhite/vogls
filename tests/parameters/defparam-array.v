module leaf #(parameter P = 0) (output [7:0] p);
    assign p = P;
endmodule

module top();
    wire [7:0] up[0:3];
    wire [7:0] down[0:3];

    // Only the selected instance of an array is overridden, whatever the direction of the range.
    leaf asc [0:3] ({up[3], up[2], up[1], up[0]});
    leaf desc [3:0] ({down[3], down[2], down[1], down[0]});

    localparam I = 1;
    defparam asc[I + 1].P = 9;
    defparam desc[1].P = 7;

    initial begin
        #1
        $vogls_assert_eq(asc[0].p, 8'd0);
        $vogls_assert_eq(asc[1].p, 8'd0);
        $vogls_assert_eq(asc[2].p, 8'd9);
        $vogls_assert_eq(asc[3].p, 8'd0);

        $vogls_assert_eq(desc[0].p, 8'd0);
        $vogls_assert_eq(desc[1].p, 8'd7);
        $vogls_assert_eq(desc[2].p, 8'd0);
        $vogls_assert_eq(desc[3].p, 8'd0);
    end
endmodule
