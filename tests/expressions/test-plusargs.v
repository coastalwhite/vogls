// vogls: plusarg=FOOBAR=12345678
// vogls: plusarg=VERBOSE
module test_plusargs;
  parameter MATCH = "FOOB";
  parameter NO_MATCH = "BAR";

  reg [8*4:1]  narrow; // fits in 32 bits
  reg [8*6:1]  mid;    // fits in 64 bits
  reg [8*16:1] wide;   // over 64 bits, zero-padded
  reg [7:0]    byte_;

  initial begin
    // Literals: a plusarg matches if it starts with the name.
    $vogls_assert_eq($test$plusargs("FOO"), 1'b1);
    $vogls_assert_eq($test$plusargs("FOOBAR="), 1'b1);
    $vogls_assert_eq($test$plusargs("FOOBAR=12345678"), 1'b1);
    $vogls_assert_eq($test$plusargs("FOOBAR=123456789"), 1'b0);
    $vogls_assert_eq($test$plusargs("OOBAR"), 1'b0);
    $vogls_assert_eq($test$plusargs("VERB"), 1'b1);
    $vogls_assert_eq($test$plusargs("VERBOSE_"), 1'b0);
    $vogls_assert_eq($test$plusargs(""), 1'b1);

    // Parameters.
    $vogls_assert_eq($test$plusargs(MATCH), 1'b1);
    $vogls_assert_eq($test$plusargs(NO_MATCH), 1'b0);

    // Registers wider than their string have leading NUL bytes, which are not part of the name.
    narrow = "FOO";
    $vogls_assert_eq($test$plusargs(narrow), 1'b1);
    mid = "FOOBA";
    $vogls_assert_eq($test$plusargs(mid), 1'b1);
    wide = "FOOBAR=1";
    $vogls_assert_eq($test$plusargs(wide), 1'b1);
    wide = "VERBOSE";
    $vogls_assert_eq($test$plusargs(wide), 1'b1);
    wide = "NOPE";
    $vogls_assert_eq($test$plusargs(wide), 1'b0);

    // `x`/`z` bits read as 0: 'Q' (0x51) with its lowest bit unknown is 'P' (0x50).
    byte_ = 8'b0101_000x;
    $vogls_assert_eq($test$plusargs(byte_), 1'b0);
    // 'W' (0x57) with its lowest bit unknown is 'V' (0x56).
    byte_ = 8'b0101_011z;
    $vogls_assert_eq($test$plusargs(byte_), 1'b1);
    // An unknown name is all NUL bytes, i.e. the empty name.
    byte_ = 8'bx;
    $vogls_assert_eq($test$plusargs(byte_), 1'b1);
  end
endmodule
