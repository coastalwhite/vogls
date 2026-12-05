// vogls: mode=four-value-logic
//
// A partially out-of-range part-select of a value that is not a signal, which is lowered to a
// `slice` instead of a `prb`.
module tb;
	function [3:0] sel(input integer base);
		reg [7:0] local;
		begin
			local = 8'b1010_0110;
			sel = local[base +: 4];
		end
	endfunction

	initial begin
		$vogls_assert_eq(sel($vogls_blackbox(-2)), 4'b10xx);
		$vogls_assert_eq(sel($vogls_blackbox(6)), 4'bxx10);
		$vogls_assert_eq(sel($vogls_blackbox(32'h7FFF_FFFF)), 4'bxxxx);
	end
endmodule
