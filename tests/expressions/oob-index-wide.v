// vogls: mode=four-value-logic
//
// An index is the value of its whole expression, not of its low 32 bits. An index past the end
// of a signal reads `x` and writes nothing.
//
// Icarus Verilog truncates wide indices to 32 bits on reads, so these expected values follow the
// LRM instead.
module tb;
	reg [7:0] a;
	reg [7:0] mem [0:3];
	reg [7:0] w;
	reg [39:0] u40;
	reg signed [39:0] s40;
	reg [99:0] u100;
	reg [31:0] u32;
	integer i;

	initial begin
		a = 8'b1010_0110;
		mem[0] = 8'h11; mem[1] = 8'h22; mem[2] = 8'h33; mem[3] = 8'h44;

		u40 = $vogls_blackbox(40'h1_0000_0003);
		$vogls_assert_eq(a[u40], 1'bx);
		$vogls_assert_eq(a[40'h1_0000_0003], 1'bx);
		$vogls_assert_eq(mem[u40], 8'bx);

		u100 = $vogls_blackbox(100'h1_0000_0000_0000_0000_0002);
		$vogls_assert_eq(a[u100], 1'bx);
		$vogls_assert_eq(a[u100 +: 2], 2'bx);

		s40 = $vogls_blackbox(-40'sd1);
		$vogls_assert_eq(a[s40], 1'bx);

		// An unsigned 32-bit index of 2^32 - 2 is not -2.
		u32 = $vogls_blackbox(32'hFFFF_FFFE);
		$vogls_assert_eq(a[u32 +: 4], 4'bx);

		// The ends of the signed 32-bit range.
		i = $vogls_blackbox(32'h7FFF_FFFE);
		$vogls_assert_eq(a[i +: 4], 4'bx);
		i = $vogls_blackbox(32'h8000_0000);
		$vogls_assert_eq(a[i -: 4], 4'bx);

		// Writes.
		w = 8'h00;
		w[u40] = 1'b1;
		$vogls_assert_eq(w, 8'h00);
		w[u32 +: 4] = 4'hf;
		$vogls_assert_eq(w, 8'h00);
		mem[u40] = 8'hff;
		$vogls_assert_eq({mem[0], mem[1], mem[2], mem[3]}, 32'h1122_3344);
	end
endmodule
