// vogls: verify-diagnostics
// vogls: backend=bytecode
// vogls: mode=two-value-logic
// vogls: fail=lower
module leaf;
    wire w;
endmodule

module tb;
    leaf u[1:0] ();
    initial $display(u.w);
endmodule
