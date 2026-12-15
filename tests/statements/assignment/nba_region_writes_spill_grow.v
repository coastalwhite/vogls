// vogls: mode=four-value-logic
module x();
    reg clk = 0;
    reg [47:0] mid = 48'h0;
    reg [511:0] wide = 512'h0;

    always @(posedge clk) begin
        if (mid == 48'h0)
            mid <= 48'h1234_5678_9abc;
        else
            wide <= {16{32'hdead_beef}};
    end

    initial begin
        #5 clk = 1; #5 clk = 0;
        $vogls_assert_eq(mid, 48'h1234_5678_9abc);
        $vogls_assert_eq(wide, 512'h0);
        #5 clk = 1; #5 clk = 0;
        $vogls_assert_eq(wide, {16{32'hdead_beef}});
    end
endmodule
