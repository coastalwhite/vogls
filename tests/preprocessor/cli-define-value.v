// vogls: define=SIZED=8'hf0
// vogls: define=WIDTH=4
// vogls: define=SUM=1 + 2
// vogls: define=PAREN=(1 + 2)
// vogls: define=EQUALS=3==3
// vogls: define=NESTED=`WIDTH+1
// vogls: define=OVERRIDDEN=1
// vogls: define=OVERRIDDEN=2
// vogls: define=REDEFINED=1
// vogls: define=NAME=some_reg
// vogls: define=COMMENT=7 // not part of the value
`define REDEFINED 2

module tb();
    reg [`WIDTH-1:0] `NAME;
    initial begin
        $vogls_assert_eq(`SIZED, 8'd240);
        $vogls_assert_eq($bits(some_reg), 4);
        // The value is substituted as is, without parentheses around it.
        $vogls_assert_eq(`SUM * 2, 5);
        // A value that starts with a parenthesis is not an argument list.
        $vogls_assert_eq(`PAREN * 2, 6);
        // Only the first `=` separates the name from the value.
        $vogls_assert_eq(`EQUALS, 1'b1);
        $vogls_assert_eq(`NESTED, 5);
        $vogls_assert_eq(`OVERRIDDEN, 2);
        $vogls_assert_eq(`REDEFINED, 2);
        $vogls_assert_eq(`COMMENT, 7);
    end
endmodule
