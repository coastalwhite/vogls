// vogls: mode=four-value-logic
//
// Partially out-of-range part-selects on signals that do not fit in a register.
module tb;
	reg [199:0] h;
	reg [199:0] w;
	integer i;

	initial begin
		h = {8'hA5, 128'h0, 64'hFEDC_BA98_7654_3210};

		i = $vogls_blackbox(-2);
		$vogls_assert_eq(h[i +: 4], 4'b00xx);
		i = $vogls_blackbox(-4);
		$vogls_assert_eq(h[i +: 68], {64'hFEDC_BA98_7654_3210, 4'bx});
		i = $vogls_blackbox(198);
		$vogls_assert_eq(h[i +: 4], 4'bxx10);
		i = $vogls_blackbox(190);
		$vogls_assert_eq(h[i +: 72], {62'bx, 8'hA5, 2'b00});

		w = 200'h0;
		i = $vogls_blackbox(-4);
		w[i +: 68] = {64'hFFFF_FFFF_FFFF_FFFF, 4'b0000};
		$vogls_assert_eq(w, {136'h0, 64'hFFFF_FFFF_FFFF_FFFF});

		w = 200'h0;
		i = $vogls_blackbox(196);
		w[i +: 8] = 8'b1001_0110;
		$vogls_assert_eq(w, {4'b0110, 196'h0});
	end
endmodule
