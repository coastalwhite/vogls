module x();
    reg clk = 0;
    reg [7:0] a = 8'h00, b = 8'h00, old_a = 8'h00;
    reg [3:0] n = 4'h0;
    reg [99:0] w = 100'h0;
    reg [47:0] m = 48'h0;
    reg [7:0] edges = 8'h00;
    reg q = 0;
    reg [299:0] wide = 300'h0;
    reg [129:0] src130 = 130'h2_1234_5678_9abc_def0_0fed_cba9_8765_4321;
    reg [7:0] c = 8'h80, d = 8'h80;
    reg [99:0] src100 = {{99{1'b1}}, 1'b0};
    reg [7:0] c_pos = 8'h00, c_neg = 8'h00, d_pos = 8'h00, d_neg = 8'h00;
    integer i, k, j;

    always @(posedge clk) begin
        // A probe after an NBA still reads the old value.
        a <= a + 8'h01;
        old_a = a;
        // Swap semantics.
        b <= a;
        // Later writes win where they overlap.
        n <= 4'hf;
        n[2] <= 1'b0;
        // Variable offsets into a wide signal, overwritten by the second write.
        w[a +: 8] <= a;
        w[a +: 8] <= ~a;
        // A wide source.
        w[99:36] <= {64{a[0]}};
        // Fully out of bounds: nothing is written.
        i = 200;
        w[i +: 4] <= 4'hf;
        // Partially out of bounds: only bits 0 and 1 are written.
        i = -2;
        m[i +: 4] <= 4'b1111;
        m[47:40] <= a;
        // A wide source clipped at an offset before the signal, which leaves 11 bits.
        k = -119;
        wide[k +: 130] <= src130;
        // An NBA that drives an edge another process waits for.
        q <= ~q;
        // Writes clipped to their single bit 7, which is a 0 under source bits of 1s: a negedge
        // on the first clock, and no change afterwards.
        j = 7;
        c[j +: 8] <= 8'b1111_1110;
        d[j +: 100] <= src100;
    end

    always @(posedge q) edges = edges + 8'h01;
    always @(posedge c[7]) c_pos = c_pos + 8'h01;
    always @(negedge c[7]) c_neg = c_neg + 8'h01;
    always @(posedge d[7]) d_pos = d_pos + 8'h01;
    always @(negedge d[7]) d_neg = d_neg + 8'h01;

    initial begin
        #5 clk = 1; #5 clk = 0;
        $vogls_assert_eq(a, 8'h01);
        $vogls_assert_eq(old_a, 8'h00);
        $vogls_assert_eq(b, 8'h00);
        $vogls_assert_eq(n, 4'b1011);
        $vogls_assert_eq(w, 100'h000000000000000000000000ff);
        $vogls_assert_eq(m, 48'h000000000003);
        $vogls_assert_eq(edges, 8'h01);
        $vogls_assert_eq(wide, 300'h424);

        #5 clk = 1; #5 clk = 0;
        $vogls_assert_eq(a, 8'h02);
        $vogls_assert_eq(old_a, 8'h01);
        $vogls_assert_eq(b, 8'h01);
        $vogls_assert_eq(w, 100'hffffffffffffffff0000001fd);
        $vogls_assert_eq(m, 48'h010000000003);
        $vogls_assert_eq(edges, 8'h01);

        #5 clk = 1; #5 clk = 0;
        $vogls_assert_eq(edges, 8'h02);
        $vogls_assert_eq(c, 8'h00);
        $vogls_assert_eq(d, 8'h00);
        $vogls_assert_eq({c_pos, c_neg, d_pos, d_neg}, {8'h00, 8'h01, 8'h00, 8'h01});
    end
endmodule
