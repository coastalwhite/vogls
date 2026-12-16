// vogls: mode=four-value-logic
// As `drive_wide_source_narrow_signal.v`, with both planes of a four-valued signal, which share
// a word on the heap.
module x();
    reg [3:0] before = 4'b1010;
    reg [3:0] f = 4'b0000;
    reg [3:0] after = 4'b0101;
    reg [99:0] unknown = {4'b10xz, 96'h0};
    integer j;

    initial begin
        // The bits 96 to 99 of the source land on the bits 0 to 3.
        j = -96;
        f[j +: 100] = unknown;
        $vogls_assert_eq(f, 4'b10xz);

        // Only the bits 98 and 99 land, on the bits 0 and 1.
        j = -98;
        f[j +: 100] = unknown;
        $vogls_assert_eq(f, 4'b1010);

        $vogls_assert_eq(before, 4'b1010);
        $vogls_assert_eq(after, 4'b0101);
    end
endmodule
