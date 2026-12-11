// vogls: verify-diagnostics
// vogls: backend=bytecode
// vogls: mode=two-value-logic
// vogls: fail=lower
module tb;
    wire [3:0] y;
    wire [2:0] a;
    and g[3:0] (y, a, 1'b1);
endmodule
