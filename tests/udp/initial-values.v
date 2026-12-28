primitive l0(output reg q, input a);
    initial q = 1'b0;
    table 1 : ? : -; endtable
endprimitive
primitive l1(output reg q, input a);
    initial q = 1'B1;
    table 1 : ? : -; endtable
endprimitive
primitive short0(output reg q, input a);
    initial q = 0;
    table 1 : ? : -; endtable
endprimitive
primitive short1(output reg q, input a);
    initial q = 1;
    table 1 : ? : -; endtable
endprimitive

module tb();
    wire a, b, c, d;
    l0 u0(a, 1'b1);
    l1 u1(b, 1'b1);
    short0 u2(c, 1'b1);
    short1 u3(d, 1'b1);
    initial #1 $vogls_assert_eq({a, b, c, d}, 4'b0101);
endmodule
