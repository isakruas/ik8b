// Copyright 2026 The ik8b Authors.
// Licensed under the Apache License, Version 2.0.
//
// simtrace: runs an Intel HEX image on simavr one instruction at a time and
// prints the architectural state after every instruction, in the format of
// `ik8bvm run --state-trace`. The lock-step harness (python3 -m ikfuzz
// lockstep) diffs the two traces to find the first instruction on which the
// simulators disagree.
//
//   simtrace <file.hex> <mcu> <limit> [<sram start>]
//
// The SRAM start address is taken from simavr's core description unless given
// (simavr leaves it unset for some parts, such as the ATtiny13A).
//
// Each line:  pc=<byte PC> sp= sreg= rampz= eind= cyc= r=<R0..R31> ram=<FNV-1a of SRAM>
// The run stops before a branch to itself with interrupts disabled (the halt
// rule shared with ik8bvm), on a crash, or after <limit> instructions.
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <simavr/sim_avr.h>
#include <simavr/sim_hex.h>
#include <simavr/sim_core.h>

int main(int argc, char **argv) {
    if (argc < 4) {
        fprintf(stderr, "usage: simtrace <file.hex> <mcu> <limit> [<sram start>]\n");
        return 2;
    }
    avr_t *a = avr_make_mcu_by_name(argv[2]);
    if (!a) { printf("status=nomcu\n"); return 1; }
    avr_init(a);
    a->frequency = 16000000;
    a->log = 0;
    uint32_t sz, base;
    uint8_t *b = read_ihex_file(argv[1], &sz, &base);
    if (!b) { printf("status=nohex\n"); return 1; }
    memcpy(a->flash + base, b, sz);
    free(b);
    a->codeend = a->flashend;
    a->pc = 0;
    long limit = atol(argv[3]);
    unsigned sram_start = argc > 4 ? strtoul(argv[4], 0, 0) : a->ioend + 1u;
    for (long n = 0; n < limit; n++) {
        avr_flashaddr_t pc = a->pc;
        uint16_t op = a->flash[pc] | (a->flash[pc + 1] << 8);
        if (op == 0xCFFF && !a->sreg[S_I]) break;
        int st = avr_run(a);
        if (st == cpu_Done || st == cpu_Crashed) { printf("status=crash\n"); return 0; }
        uint8_t sreg = 0;
        for (int i = 0; i < 8; i++) if (a->sreg[i]) sreg |= 1 << i;
        uint16_t sp = a->data[R_SPL] | (a->data[R_SPH] << 8);
        uint32_t h = 0x811C9DC5u;
        for (unsigned i = sram_start; i <= a->ramend; i++) { h ^= a->data[i]; h *= 0x01000193u; }
        printf("pc=%06X sp=%04X sreg=%02X rampz=%02X eind=%02X cyc=%llu r=",
               (unsigned)a->pc, sp, sreg, a->rampz ? a->data[a->rampz] : 0,
               a->eind ? a->data[a->eind] : 0, (unsigned long long)a->cycle);
        for (int i = 0; i < 32; i++) printf("%02X", a->data[i]);
        printf(" ram=%08X\n", h);
    }
    return 0;
}
