// vogls: verify-diagnostics
// vogls: backend=bytecode
// vogls: mode=two-value-logic
// vogls: fail=elaborate
module leaf #(parameter P = 0);
endmodule

module tb;
    leaf u[1:0] ();
    defparam u.P = 2;
endmodule
