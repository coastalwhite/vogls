// vogls: verify-diagnostics
// vogls: fail=lower
// `always @(ev)` on an event must not report the event itself as an invalid signal when another
// error is present.
module tb;
    event ev, other;
    integer n = 0;

    always @(ev) n = n + 1;

    initial n = other + 1;
endmodule
