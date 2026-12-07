module test_plusargs_none;
  reg [7:0] byte_;

  initial begin
    // Without plusargs, nothing matches, not even the empty name.
    $vogls_assert_eq($test$plusargs("FOO"), 1'b0);
    $vogls_assert_eq($test$plusargs(""), 1'b0);
    byte_ = 8'bx;
    $vogls_assert_eq($test$plusargs(byte_), 1'b0);
  end
endmodule
