// vogls: verify-diagnostics
// vogls: backend=bytecode
// vogls: mode=two-value-logic
// vogls: fail=elaborate
module a #(parameter P = 0);
endmodule

module b;
    // Resolves upwards to the sibling instance `tb.ua`.
    defparam ua.P = 2;
endmodule

module tb;
    a ua ();
    b ub ();

    // A defparam in a generate block can only change parameters below that block.
    if (1) begin : g
        defparam ua.P = 3;
    end
endmodule
