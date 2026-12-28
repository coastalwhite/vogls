// vogls: verify-diagnostics
// vogls: backend=bytecode
// vogls: mode=two-value-logic
// vogls: fail=parse
// vogls: define=VALUE=8 +;
module tb();
    reg [7:0] x;
    initial x = `VALUE;
endmodule
