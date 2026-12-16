// A source wider than a word, driven at a variable offset into a signal of less than a word. Such
// a signal does not start at a word on the heap, and its neighbours must be left alone.
module x();
    reg [7:0] before = 8'ha5;
    reg [7:0] d = 8'h80;
    reg [7:0] after = 8'h5a;
    reg [11:0] e = 12'h000;
    reg [99:0] src = {{99{1'b1}}, 1'b0};
    integer j;

    initial begin
        // Only bit 0 of the source lands in the signal, on its bit 7.
        j = 7;
        d[j +: 100] = src;
        $vogls_assert_eq(d, 8'h00);

        // The source starts before the signal: its bits 96 to 99 land on the bits 0 to 3.
        j = -96;
        d[j +: 100] = src;
        $vogls_assert_eq(d, 8'h0f);

        // The whole signal is written from the middle of the source.
        j = -40;
        e[j +: 100] = src;
        $vogls_assert_eq(e, 12'hfff);

        // Fully out of bounds.
        j = 8;
        d[j +: 100] = src;
        j = -100;
        d[j +: 100] = src;
        $vogls_assert_eq(d, 8'h0f);

        $vogls_assert_eq(before, 8'ha5);
        $vogls_assert_eq(after, 8'h5a);
    end
endmodule
