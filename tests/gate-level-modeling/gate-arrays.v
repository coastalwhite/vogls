// vogls: mode=four-value-logic
// Arrays of gate instances. IEEE Std 1364-2005 7.1.5: a terminal of one bit is connected to every
// instance, a terminal of as many bits as instances gives every instance its own bit.
module driver(in, out, en);
    input [3:0] in;
    output [3:0] out;
    input en;
    bufif0 ar[3:0] (out, in, en); // array of three-state buffers
endmodule

module tb;
    reg [3:0] a, b;
    reg en;

    wire [3:0] y_nand, y_xor, y_not, y_buf, y_notif1, y_nmos, y_cmos, y_driver;
    nand   g1[3:0] (y_nand, a, b);
    xor    g2[0:3] (y_xor, a, en);
    not    g3[3:0] (y_not, a);
    buf    g4[3:0] (y_buf, a);
    notif1 g5[3:0] (y_notif1, a, en);
    nmos   g6[3:0] (y_nmos, a, b);
    cmos   g7[3:0] (y_cmos, a, b, ~b);
    driver d (a, y_driver, en);

    // Every instance drives the same scalar.
    wire shared;
    bufif1 g8[3:0] (shared, a, b);

    // A scalar output with a pull gate array.
    wire [3:0] p;
    pullup p1[3:0] (p);

    // Every instance connects its bit of `t1` to `t0`.
    wire [3:0] t1;
    wire t0;
    tran tr[3:0] (t1, t0);
    assign t1[2] = 1'b1;

    initial begin
        a = 4'b1100;
        b = 4'b1010;
        en = 0;
        #1;
        $vogls_assert_eq(y_nand, 4'b0111);
        $vogls_assert_eq(y_xor, 4'b1100);
        $vogls_assert_eq(y_not, 4'b0011);
        $vogls_assert_eq(y_buf, 4'b1100);
        $vogls_assert_eq(y_notif1, 4'bzzzz);
        $vogls_assert_eq(y_nmos, 4'b1z0z);
        $vogls_assert_eq(y_cmos, 4'b1z0z);
        $vogls_assert_eq(y_driver, 4'b1100);
        $vogls_assert_eq(shared, 1'bx);
        $vogls_assert_eq(p, 4'b1111);
        $vogls_assert_eq(t1, 4'b1111);
        $vogls_assert_eq(t0, 1'b1);

        en = 1;
        b = 4'b0100;
        #1;
        $vogls_assert_eq(y_xor, 4'b0011);
        $vogls_assert_eq(y_notif1, 4'b0011);
        $vogls_assert_eq(y_nmos, 4'bz1zz);
        $vogls_assert_eq(y_driver, 4'bzzzz);
        $vogls_assert_eq(shared, 1'b1);

        b = 4'b0000;
        #1;
        $vogls_assert_eq(shared, 1'bz);
    end
endmodule
