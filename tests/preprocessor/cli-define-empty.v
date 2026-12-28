// vogls: define=FLAG
// vogls: define=EMPTY=
`ifndef FLAG
`include "flag-is-not-defined.v"
`endif
`ifndef EMPTY
`include "empty-is-not-defined.v"
`endif

module tb();
    initial $vogls_assert_eq(1 `FLAG + `EMPTY 1, 2);
endmodule
