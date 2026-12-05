// vogls: mode=four-value-logic
//
// A part-select with a negative base reads `x` for the bits before its signal, also when the
// signal is aliased to a slice of a wider signal. The neighbouring bits of the wider signal must
// not leak into the select.
module tb;
   integer i;

   // A net aliased to the high bits of a variable.
   reg  [7:0] b;
   wire [3:0] n = b[7:4];
   wire [3:0] sn = n[i +: 4];

   // A variable that drives the high bits of a net, next to constant bits.
   reg  [3:0] v;
   wire [7:0] w;
   assign w[7:4] = v;
   assign w[3:0] = 4'b1111;
   wire [3:0] sv = v[i +: 4];

   initial begin
      b = 8'b0101_1111; v = 4'b0101; i = -2;
      #1;
      $vogls_assert_eq(sn, 4'b01xx);
      $vogls_assert_eq(sv, 4'b01xx);

      i = 32'h7FFF_FFFF;
      #1;
      $vogls_assert_eq(sn, 4'bxxxx);
      $vogls_assert_eq(sv, 4'bxxxx);
   end
endmodule
