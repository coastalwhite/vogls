// The shape of the yosys techmap files (e.g. quicklogic `brams_map.v`): the defparam comes before
// the instance it targets, and its value concatenates sized localparams, some of which come from a
// constant function of the module parameters.
module bram_cell #(parameter [15:0] MODE_BITS = 16'h0, parameter W = 1) (output [15:0] mode, output [7:0] w);
    assign mode = MODE_BITS;
    assign w = W;
endmodule

module wrapper #(parameter WIDTH = 9) (output [15:0] mode, output [7:0] w);
    function [2:0] mode_of(input integer width);
        case (width)
            9: mode_of = 3'd4;
            18: mode_of = 3'd2;
            default: mode_of = 3'd1;
        endcase
    endfunction

    localparam [2:0] RMODE = mode_of(WIDTH);
    localparam [10:0] UPAF = 11'd10;
    localparam [0:0] SYNC = 1'd1;

    defparam _TECHMAP_REPLACE_.MODE_BITS = { 1'b0, RMODE, UPAF, SYNC };

    bram_cell _TECHMAP_REPLACE_ (mode, w);
endmodule

module top();
    wire [15:0] m9, m18;
    wire [7:0] w9, w18;

    wrapper              u9 (m9, w9);
    wrapper #(.WIDTH(18)) u18 (m18, w18);

    initial begin
        #1
        $vogls_assert_eq(m9, {1'b0, 3'd4, 11'd10, 1'b1});
        $vogls_assert_eq(m18, {1'b0, 3'd2, 11'd10, 1'b1});
        // Untouched parameters keep their default.
        $vogls_assert_eq(w9, 8'd1);
        $vogls_assert_eq(w18, 8'd1);
    end
endmodule
