// vogls: verify-stdout
module tb;
`ifdef A
    initial #1 $display("A");
`elsif B
    initial #1 $display("B");
`else
    initial #1 $display("else");
`endif

`define A
`ifdef A
    initial #2 $display("def.A");
`elsif B
    initial #2 $display("def.B");
`else
    initial #2 $display("def.else");
`endif

`undef A
`define B
`ifdef A
    initial #3 $display("B.A");
`elsif B
    initial #3 $display("B.B");
`elsif C
    initial #3 $display("B.C");
`else
    initial #3 $display("B.else");
`endif

`define C
`ifdef A
    initial #4 $display("C.A");
`elsif C
    initial #4 $display("C.C");
`elsif B
    initial #4 $display("C.B");
`endif

`ifndef A
`ifdef B
    initial #5 $display("nested.B");
`elsif C
    initial #5 $display("nested.C");
`endif
`elsif C
    initial #5 $display("nested.outer.C");
`endif
endmodule
