// vogls: verify-diagnostics
// vogls: backend=bytecode
// vogls: mode=two-value-logic
// vogls: fail=elaborate
module leaf #(parameter P = 0);
endmodule

module tb;
    leaf u ();
    defparam u.missing.P = 2;
endmodule
