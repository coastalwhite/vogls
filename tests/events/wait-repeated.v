// A process waiting with `@(ev)` wakes once per trigger, across time steps and delta cycles.
module tb;
    event ev;
    integer n = 0;

    initial forever begin
        @(ev);
        n = n + 1;
    end

    initial begin
        #1 -> ev;
        #1 $vogls_assert_eq(n, 1);
        -> ev;
        #0;
        -> ev;
        #1 $vogls_assert_eq(n, 3);
    end
endmodule
