// vogls: define=CLI_WIDTH=4
`define WIDTH 8

module tb();
    initial begin
        $vogls_assert_eq(`CLI_WIDTH'd3, 4'b0011);
        $vogls_assert_eq(`WIDTH'hf0, 8'b11110000);
        $vogls_assert_eq(`WIDTH'b101, 8'd5);
        $vogls_assert_eq(`WIDTH'o17, 8'd15);
        $vogls_assert_eq($bits(`WIDTH'd3), 8);
        $vogls_assert_eq(`CLI_WIDTH'sb1111 < 0, 1'b1);
        $vogls_assert_eq({`CLI_WIDTH'd1, `CLI_WIDTH'd2}, 8'h12);
        $vogls_assert_eq(4 'd3, 4'd3);
        $vogls_assert_eq(4/* size */'d3, 4'd3);
        $vogls_assert_eq(1_6'd3, 16'd3);
    end
endmodule
