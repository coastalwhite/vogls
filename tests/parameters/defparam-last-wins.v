module leaf #(parameter P = 0) (output [7:0] p);
    assign p = P;
endmodule

module top();
    wire [7:0] p;

    // The last defparam in the source text wins, also when the earlier one is found later during
    // elaboration because it is deeper in the hierarchy.
    if (1) begin : blk
        defparam l.P = 1;
        leaf l (p);
    end
    defparam blk.l.P = 2;

    initial begin
        #1
        $vogls_assert_eq(p, 8'd2);
    end
endmodule
