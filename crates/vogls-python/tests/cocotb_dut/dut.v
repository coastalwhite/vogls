`timescale 1ns/1ps

module counter (
    input            clk,
    input            rst,
    input            en,
    output reg [7:0] count
);
  always @(posedge clk) begin
    if (rst) count <= 8'd0;
    else if (en) count <= count + 8'd1;
  end
endmodule

module dut #(
    parameter WIDTH = 8
) (
    input              clk,
    input              rst,
    input              en,
    input  [WIDTH-1:0] a,
    input  [WIDTH-1:0] b,
    output [  WIDTH:0] sum,
    output [WIDTH-1:0] count
);
  assign sum = a + b;

  reg [WIDTH-1:0] a_delayed;
  always @(a) #1 a_delayed = a;

  counter u_counter (
      .clk  (clk),
      .rst  (rst),
      .en   (en),
      .count(count)
  );

  genvar i;
  generate
    for (i = 0; i < 2; i = i + 1) begin : g
      wire [WIDTH-1:0] tap;
      assign tap = count + i;
    end
  endgenerate
endmodule
