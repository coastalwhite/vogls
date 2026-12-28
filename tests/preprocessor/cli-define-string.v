// vogls: verify-stdout
// vogls: define=MESSAGE="a = b, // c"
module tb();
    initial $display("%s", `MESSAGE);
endmodule
