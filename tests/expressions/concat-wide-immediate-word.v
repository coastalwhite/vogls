// A wide concatenation with a small constant on the right reads the constant from a heap word
// that it shares with other constants. Only its own bits may end up in the result.
module x();
    reg [149:0] a = 150'h0;
    wire [159:0] w0 = {a, 10'h000};
    wire [159:0] w1 = {a, 10'h3ff};
    wire [159:0] w2 = {a, 10'h155};
    wire [159:0] w3 = {a, 10'h2aa};
    wire [159:0] w4 = {a, 10'h0f0};
    wire [159:0] w5 = {a, 10'h00f};

    initial begin
        a = 150'h1;
        #1;
        $vogls_assert_eq(w0, 160'h400);
        $vogls_assert_eq(w1, 160'h7ff);
        $vogls_assert_eq(w2, 160'h555);
        $vogls_assert_eq(w3, 160'h6aa);
        $vogls_assert_eq(w4, 160'h4f0);
        $vogls_assert_eq(w5, 160'h40f);
    end
endmodule
