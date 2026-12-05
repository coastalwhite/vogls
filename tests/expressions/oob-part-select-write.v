// vogls: mode=four-value-logic
//
// A part-select write that is partially out of range writes the bits inside of the range only.
module tb;
	reg [7:0] w;
	reg signed [39:0] s40;
	integer i;

	initial begin
		w = 8'h00;
		i = $vogls_blackbox(-2);
		w[i +: 4] = 4'b1001;
		$vogls_assert_eq(w, 8'b0000_0010);

		w = 8'h00;
		w[-2 +: 4] = 4'b1001;
		$vogls_assert_eq(w, 8'b0000_0010);

		w = 8'h00;
		i = $vogls_blackbox(6);
		w[i +: 4] = 4'b1001;
		$vogls_assert_eq(w, 8'b0100_0000);

		w = 8'h00;
		i = $vogls_blackbox(1);
		w[i -: 4] = 4'b1001;
		$vogls_assert_eq(w, 8'b0000_0010);

		w = 8'h00;
		s40 = $vogls_blackbox(-40'sd2);
		w[s40 +: 4] = 4'b1001;
		$vogls_assert_eq(w, 8'b0000_0010);
	end
endmodule
