// vogls: mode=four-value-logic
module x();
    reg clk = 0;
    reg [7:0] narrow = 8'h00;
    reg [47:0] mid = 48'h0;
    reg [99:0] wide = 100'h0;
    reg [7:0] idx = 8'h00;

    always @(posedge clk) begin
        narrow[3:0] <= 4'bx1z0;
        mid <= {16'hzzzz, 32'h1234_5678};
        mid[2 +: 4] <= 4'bxxxx;
        wide[90:20] <= {71{1'bz}};
        idx = 8'bx;
        narrow[idx +: 2] <= 2'b11;
        wide[idx +: 2] <= 2'b11;
    end

    initial begin
        #5 clk = 1; #5 clk = 0;
        $vogls_assert_eq(narrow, 8'b0000x1z0);
        $vogls_assert_eq(mid, 48'bzzzzzzzzzzzzzzzz_00010010001101000101011001xxxx00);
        $vogls_assert_eq(wide, {9'h0, {71{1'bz}}, 20'h0});
    end
endmodule
