// vogls: mode=four-value-logic
//
// A part-select that is wider than its signal.
module tb;
	reg [7:0] a;
	reg signed [3:0] s4;

	initial begin
		a = 8'b1010_0110;
		s4 = $vogls_blackbox(-4'sd8);
		$vogls_assert_eq(a[s4 +: 10], 10'b10xx_xxxx_xx);
		s4 = $vogls_blackbox(4'sd0);
		$vogls_assert_eq(a[s4 +: 10], 10'bxx10_1001_10);
	end
endmodule
