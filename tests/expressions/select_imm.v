// A conditional with a constant arm becomes a select with an immediate. Exercise the edges of
// the inline immediate ranges and both arm positions, in registers and on the heap.
module tb;
	reg [7:0] a8;
	reg [63:0] a64;
	reg [99:0] a100;
	reg a1;
	reg t, f;

	initial begin
		a8 = 8'h3c;
		a64 = 64'h0123_4567_89ab_cdef;
		a100 = {36'h9_8765_4321, 64'h0fed_cba9_8765_4321};
		a1 = 1'b1;
		t = $vogls_blackbox(1'b1);
		f = $vogls_blackbox(1'b0);

		// Fits a signed 6-bit immediate: 31, -32 and -1.
		$vogls_assert_eq(t ? a8 : 8'h1f, 8'h3c);
		$vogls_assert_eq(f ? a8 : 8'h1f, 8'h1f);
		$vogls_assert_eq(f ? a8 : 8'he0, 8'he0);
		$vogls_assert_eq(f ? 8'hff : a8, 8'h3c);
		$vogls_assert_eq(t ? 8'hff : a8, 8'hff);

		// Does not fit: 32 and 127.
		$vogls_assert_eq(f ? a8 : 8'h20, 8'h20);
		$vogls_assert_eq(t ? 8'h7f : a8, 8'h7f);
		$vogls_assert_eq(f ? 8'h7f : a8, 8'h3c);

		// Full-width registers.
		$vogls_assert_eq(f ? a64 : 64'hffff_ffff_ffff_ffff, 64'hffff_ffff_ffff_ffff);
		$vogls_assert_eq(t ? a64 : 64'hffff_ffff_ffff_ffff, 64'h0123_4567_89ab_cdef);
		$vogls_assert_eq(f ? a64 : 64'h8000_0000_0000_0000, 64'h8000_0000_0000_0000);
		$vogls_assert_eq(t ? 64'h8000_0000_0000_0000 : a64, 64'h8000_0000_0000_0000);

		// Scalars.
		$vogls_assert_eq(f ? a1 : 1'b0, 1'b0);
		$vogls_assert_eq(t ? a1 : 1'b0, 1'b1);
		$vogls_assert_eq(f ? 1'b0 : a1, 1'b1);

		// Heap.
		$vogls_assert_eq(t ? a100 : 100'h5, a100);
		$vogls_assert_eq(f ? a100 : 100'h5, 100'h5);
		$vogls_assert_eq(t ? 100'hf_0000_0000_0000_0000_0000_0000 : a100,
		                 100'hf_0000_0000_0000_0000_0000_0000);
		$vogls_assert_eq(f ? 100'hf_0000_0000_0000_0000_0000_0000 : a100, a100);
	end
endmodule
