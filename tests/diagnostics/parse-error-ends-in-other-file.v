// vogls: verify-diagnostics
// vogls: backend=bytecode
// vogls: mode=two-value-logic
// vogls: fail=parse
// vogls: define=LAST=bar
module tb();
    initial wait (1 foo `LAST) ;
endmodule
