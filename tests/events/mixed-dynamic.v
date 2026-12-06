// vogls: verify-diagnostics
// vogls: fail=lower
module tb;
    event ev;
    reg [3:0] d = 0;
    integer i = 1;

    initial @(ev or d[i]) $display("woken");
endmodule
