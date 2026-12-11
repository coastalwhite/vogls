// vogls: verify-diagnostics
// vogls: backend=bytecode
// vogls: mode=two-value-logic
// vogls: fail=lower
module leaf;
    wire w;
endmodule

module tb;
    leaf u[3:1] ();
    initial $display(u[0].w);
endmodule
