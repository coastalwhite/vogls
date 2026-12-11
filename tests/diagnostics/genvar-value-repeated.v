// vogls: verify-diagnostics
// vogls: backend=bytecode
// vogls: mode=two-value-logic
// vogls: fail=elaborate
module tb;
    genvar i;
    for (i = 0; i < 4; i = i + 2 - i) begin : g
        wire w;
    end
endmodule
