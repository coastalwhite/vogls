// vogls: mode=four-value-logic
//
// A conditional with a constant arm and an `x` or `z` condition merges the arms.
module tb;
	reg [7:0] a8;
	reg [99:0] a100;
	reg x, z, t, f;

	initial begin
		a8 = 8'h3c;
		a100 = {36'h1, 64'h1};
		x = $vogls_blackbox(1'bx);
		z = $vogls_blackbox(1'bz);
		t = $vogls_blackbox(1'b1);
		f = $vogls_blackbox(1'b0);

		$vogls_assert_eq(x ? a8 : 8'h0f, 8'b00xx_11xx);
		$vogls_assert_eq(z ? 8'h0f : a8, 8'b00xx_11xx);
		$vogls_assert_eq(x ? a8 : 8'hff, 8'bxx11_11xx);
		$vogls_assert_eq(x ? a8 : 8'h3c, 8'h3c);

		// Immediates with special values.
		$vogls_assert_eq(t ? 8'bxxxx_zzzz : a8, 8'bxxxx_zzzz);
		$vogls_assert_eq(f ? 8'bxxxx_zzzz : a8, 8'h3c);
		$vogls_assert_eq(f ? a8 : 8'bx, 8'bx);
		$vogls_assert_eq(x ? a8 : 8'bx, 8'bx);

		// Heap.
		$vogls_assert_eq(x ? a100 : {36'h1, 64'h3}, {36'h1, 62'h0, 1'bx, 1'b1});
		$vogls_assert_eq(t ? 100'bx : a100, 100'bx);
	end
endmodule
