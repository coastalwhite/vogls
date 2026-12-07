// A constant bit-select in an event control only wakes on changes to that bit, also for edges and
// for array elements.
module tb;
    reg [7:0] x = 0;
    reg [7:0] m [0:3];
    integer n_any = 0, n_pos = 0, n_neg = 0, n_mem = 0;
    reg initialized;

    always @(x[3]) if (initialized) n_any = n_any + 1;
    always @(posedge x[3]) if (initialized) n_pos = n_pos + 1;
    always @(negedge x[3]) if (initialized) n_neg = n_neg + 1;
    always @(m[3]) if (initialized) n_mem = n_mem + 1;

    initial begin
        m[0] = 0; m[1] = 0; m[2] = 0; m[3] = 0;

        #0 initialized = 1'b1;

        #1 x[0] = 1;
        #1;
        $vogls_assert_eq(n_any, 0);
        $vogls_assert_eq(n_pos, 0);
        $vogls_assert_eq(n_neg, 0);

        x[3] = 1;
        #1;
        $vogls_assert_eq(n_any, 1);
        $vogls_assert_eq(n_pos, 1);
        $vogls_assert_eq(n_neg, 0);

        x[3] = 0;
        #1;
        $vogls_assert_eq(n_any, 2);
        $vogls_assert_eq(n_pos, 1);
        $vogls_assert_eq(n_neg, 1);

        m[0] = 1;
        #1 $vogls_assert_eq(n_mem, 0);
        m[3] = 1;
        #1 $vogls_assert_eq(n_mem, 1);
    end
endmodule
