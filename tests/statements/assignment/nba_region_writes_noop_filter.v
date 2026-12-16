// Scheduled writes that would leave their signal unchanged are dropped when they are scheduled.
// That is only right if the signal is the same when the region commits.
module x();
    reg clk = 0;
    // Only written by non-blocking assignments.
    reg a, b;
    reg [7:0] c, d;
    reg [3:0] e;
    reg [47:0] g;
    reg [3:0] h;
    reg [7:0] k;
    reg [99:0] w;
    integer i;
    // Also written by a blocking assignment.
    reg f;
    reg [3:0] p;
    integer events;

    always @(b) events = events + 1;

    always @(posedge clk) begin
        // The last write wins, also when it writes the value from before the first one.
        a <= ~a;
        a <= a;
        c <= c + 1;
        c <= c;
        // A partial write is pending when the full write of the old value is scheduled.
        d[0] <= ~d[0];
        d <= d;
        // The same value twice, then a new one.
        e <= e;
        e <= e;
        e <= e + 1;
        g <= ~g;
        g <= g;
        // An unknown value stays pending like any other.
        h <= 4'b10xz;
        h <= h;
        // A write at a variable offset and a wide write are pending as well.
        k[i] <= ~k[i];
        k <= k;
        w <= ~w;
        w[7:0] <= w[7:0];
        // Unchanged: no event.
        b <= b;
        // A blocking write after the scheduled write of the old value.
        f <= f;
        f = ~f;
        // A scheduled write of one bit next to a blocking write of another one, which the
        // commit has to leave alone.
        p[0] <= 1'b1;
        p[1] = 1'b1;
    end

    initial begin
        events = 0;
        f = 0;
        p = 4'b0000;
        #1;
        @(negedge clk);
        a <= 0; b <= 1; c <= 8'h10; d <= 8'h55; e <= 4'h3;
        g <= 48'h1234_5678_9abc; h <= 4'h9; k <= 8'ha5; w <= 100'h3c;
        i = 2;
        // One clock edge, so that a write that is wrongly dropped is not undone by a second one.
        #1 events = 0;
        @(negedge clk);
        $vogls_assert_eq(a, 1'b0);
        $vogls_assert_eq(b, 1'b1);
        $vogls_assert_eq(c, 8'h10);
        $vogls_assert_eq(d, 8'h55);
        $vogls_assert_eq(e, 4'h4);
        $vogls_assert_eq(f, 1'b0);
        $vogls_assert_eq(p, 4'b0011);
        $vogls_assert_eq(g, 48'h1234_5678_9abc);
        $vogls_assert_eq(h, 4'h9);
        $vogls_assert_eq(k, 8'ha5);
        $vogls_assert_eq(w[7:0], 8'h3c);
        $vogls_assert_eq(w[99:8], ~92'h0);
        $vogls_assert_eq(events, 0);
        $finish;
    end

    always #5 clk = ~clk;
endmodule
