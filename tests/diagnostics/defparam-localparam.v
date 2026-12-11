// vogls: verify-diagnostics
// vogls: backend=bytecode
// vogls: mode=two-value-logic
// vogls: fail=elaborate
module leaf;
    localparam L = 1;
endmodule

module tb;
    leaf u ();
    defparam u.L = 2;
endmodule
