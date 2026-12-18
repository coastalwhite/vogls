`timescale 1 fs / 1 fs

module tb();

    reg clk = 0, resetn = 0;

    wire        mem_valid;
    reg         mem_ready;
    wire [ 3:0] mem_wstrb;
    // Sv32 physical addresses are 34 bits wide. Translation is off in machine
    // mode, so the top two bits are always zero here.
    wire [33:0] mem_addr;
    wire [31:0] mem_wdata;
    reg  [31:0] mem_rdata;

    wire [31:0] retired_pc;
    wire [63:0] timer_counter;
    wire        is_instruction;
    wire        icache_flush;

    kianv_sv32 #(
        .RESET_ADDR(32'h0000_0000)
    ) cpu (
        .clk            (clk),
        .resetn         (resetn),
        // Only scales the timer, which nothing here reads: 1 MHz in Q8.8.
        .sysclk_mhz_q8_8(16'h0100),
        .mem_valid      (mem_valid),
        .mem_ready      (mem_ready),
        .mem_wstrb      (mem_wstrb),
        .mem_addr       (mem_addr),
        .mem_wdata      (mem_wdata),
        .mem_rdata      (mem_rdata),
        .PC             (retired_pc),
        .access_fault   (1'b0),
        .IRQ3           (1'b0),
        .IRQ7           (1'b0),
        .IRQ9           (1'b0),
        .IRQ11          (1'b0),
        .timer_counter  (timer_counter),
        .is_instruction (is_instruction),
        .icache_flush   (icache_flush)
    );

    // `memory` holds the text section and is written from the host before the
    // simulation starts; `data_mem` backs everything from 1024 upwards.
    reg [31:0] memory   [0:255];
    reg [31:0] data_mem [0:1000];

    always begin
        clk = 0;
        #1 clk = 1;
        #1 ;
    end

    // One wait state, as the PicoRV32 testbench has: `mem_ready` is raised
    // for a single cycle in answer to `mem_valid`.
    //
    // The memory writes are blocking: the read of each comes first in this
    // block, so it still sees the old word, and vogls commits a nonblocking
    // write to an array by merging the whole array.
    always @(posedge clk) begin
        mem_ready <= 0;
        if (resetn && mem_valid && !mem_ready) begin
            mem_ready <= 1;
            if (mem_addr < 1024) begin
                mem_rdata <= memory[mem_addr[9:2]];
                if (mem_wstrb[0]) memory[mem_addr[9:2]][ 7: 0] = mem_wdata[ 7: 0];
                if (mem_wstrb[1]) memory[mem_addr[9:2]][15: 8] = mem_wdata[15: 8];
                if (mem_wstrb[2]) memory[mem_addr[9:2]][23:16] = mem_wdata[23:16];
                if (mem_wstrb[3]) memory[mem_addr[9:2]][31:24] = mem_wdata[31:24];
            end else begin
                mem_rdata <= data_mem[(mem_addr - 1024) >> 2];
                if (mem_wstrb[0]) data_mem[(mem_addr - 1024) >> 2][ 7: 0] = mem_wdata[ 7: 0];
                if (mem_wstrb[1]) data_mem[(mem_addr - 1024) >> 2][15: 8] = mem_wdata[15: 8];
                if (mem_wstrb[2]) data_mem[(mem_addr - 1024) >> 2][23:16] = mem_wdata[23:16];
                if (mem_wstrb[3]) data_mem[(mem_addr - 1024) >> 2][31:24] = mem_wdata[31:24];
            end
        end
    end

    // ------------------------------------------------------------------
    // Monitor
    //
    // KianV is a multi-cycle core: one instruction at a time walks through the
    // states of `main_fsm`. While it is fetched (state 0, FETCH) its address
    // is the program counter; fetching latches it into `OldPC`, which the core
    // exports as `PC` and which every later state belongs to.
    // ------------------------------------------------------------------
    wire [ 5:0] state    = cpu.control_unit_I.main_fsm_I.state;
    wire [31:0] fetch_pc = cpu.datapath_unit_I.PC;

    // Latched so the host sees the trap on the cycle it samples. The program
    // ends in an `ecall`, which raises `exception_event` like every other
    // trap does.
    reg trap_q;
    always @(posedge clk) begin
        if (!resetn)
            trap_q <= 1'b0;
        else
            trap_q <= trap_q || cpu.exception_event;
    end

endmodule
