// vogls: verify-diagnostics
// vogls: fail=lower
module tb;
    event ev [0:3];
    integer i = 1;

    initial @(ev[i]) $display("woken");
endmodule
