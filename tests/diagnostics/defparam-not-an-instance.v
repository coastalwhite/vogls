// vogls: verify-diagnostics
// vogls: backend=bytecode
// vogls: mode=two-value-logic
// vogls: fail=elaborate
module tb;
    if (1) begin : blk
        localparam P = 1;
    end
    defparam blk.P = 2;
endmodule
