// vogls: mode=four-value-logic
// vogls: verify-stdout[sort-lines]
// Every instance of an array of gate instances has its own inertial delay.
`timescale 1fs/1fs
module tb;
    reg [1:0] a;
    wire [1:0] y, z;
    buf #3     d[1:0] (y, a);
    buf #(2,5) r[1:0] (z, a);
    initial begin
        $monitor("[T=%3t] y = %b, z = %b", $time, y, z);
        a = 2'b00;
        #10 a[0] = 1;
        // Must not delay `y[0]`.
        #2  a[1] = 1;
        #10 a = 2'b10;
    end
endmodule
