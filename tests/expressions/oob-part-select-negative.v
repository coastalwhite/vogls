// vogls: mode=four-value-logic
//
// A part-select that is partially out of range reads `x` for the bits outside of the range and
// the selected bits for the bits inside of it, also when its base is negative.
module tb;
	reg [7:0] a;
	reg [3:-4] b;
	reg signed [3:0] s4;
	reg signed [39:0] s40;
	reg signed [99:0] s100;
	integer i;

	initial begin
		a = 8'b1010_0110;
		b = 8'b1100_0101;

		i = $vogls_blackbox(-2);
		$vogls_assert_eq(a[i +: 4], 4'b10xx);
		$vogls_assert_eq(a[-2 +: 4], 4'b10xx);
		i = $vogls_blackbox(1);
		$vogls_assert_eq(a[i -: 4], 4'b10xx);
		i = $vogls_blackbox(6);
		$vogls_assert_eq(a[i +: 4], 4'bxx10);
		i = $vogls_blackbox(-1);
		$vogls_assert_eq(a[i], 1'bx);

		s40 = $vogls_blackbox(-40'sd2);
		$vogls_assert_eq(a[s40 +: 4], 4'b10xx);
		s100 = $vogls_blackbox(-100'sd2);
		$vogls_assert_eq(a[s100 +: 4], 4'b10xx);

		// A negative least-significant bit.
		s4 = $vogls_blackbox(-4'sd2);
		$vogls_assert_eq(b[s4], 1'b1);
		i = $vogls_blackbox(-6);
		$vogls_assert_eq(b[i +: 4], 4'b01xx);
		i = $vogls_blackbox(2);
		$vogls_assert_eq(b[i +: 4], 4'bxx11);
		i = $vogls_blackbox(-5);
		$vogls_assert_eq(b[i], 1'bx);
	end
endmodule
