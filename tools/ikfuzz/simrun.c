// Copyright 2026 The ik8b Authors.
// Licensed under the Apache License, Version 2.0.
//
// simrun: runs an Intel HEX image on simavr (the independent reference
// simulator) with the same interface as `ik8b --sim-hex`, so the differential
// harness can execute one image on both simulators and compare the results.
//
//   simrun <file.hex> <mcu> <limit> [--poke ADDR=VAL]... [--peek ADDR]... [--eep FILE.eep]
//
// Prints one machine-readable line:
//   status=<halt|limit|crash> instr=<n> cycles=<n> minsp=0x<sp> peek=<hex bytes>
// A run halts when the CPU executes a branch to itself with interrupts
// disabled (`loop * {}` at the end of @main), the same rule ik8bvm uses.
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <simavr/sim_avr.h>
#include <simavr/sim_hex.h>
#include <simavr/sim_core.h>
#include <simavr/avr_eeprom.h>

int main(int argc, char **argv) {
    if (argc < 4) {
        fprintf(stderr, "usage: simrun <file.hex> <mcu> <limit> [--poke A=V]... [--peek A]... [--eep F]\n");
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
    unsigned peeks[64]; int npeek = 0;
    for (int i = 4; i < argc; i++) {
        if (!strcmp(argv[i], "--poke") && i + 1 < argc) {
            char *eq = strchr(argv[++i], '=');
            if (!eq) return 2;
            *eq = 0;
            unsigned addr = strtoul(argv[i], 0, 0), val = strtoul(eq + 1, 0, 0);
            a->data[addr] = (uint8_t)val;
        } else if (!strcmp(argv[i], "--peek") && i + 1 < argc && npeek < 64) {
            peeks[npeek++] = strtoul(argv[++i], 0, 0);
        } else if (!strcmp(argv[i], "--eep") && i + 1 < argc) {
            // Initial EEPROM contents (an Intel HEX .eep image).
            uint32_t esz, ebase;
            uint8_t *e = read_ihex_file(argv[++i], &esz, &ebase);
            if (!e) { printf("status=noeep\n"); return 1; }
            avr_eeprom_desc_t d = { .ee = e, .offset = (uint16_t)ebase, .size = esz };
            // simavr 1.6 copies the image but then reports -1 from this
            // ioctl, so the return value carries no information.
            avr_ioctl(a, AVR_IOCTL_EEPROM_SET, &d);
            free(e);
        }
    }
    long n = 0;
    const char *status = "limit";
    uint16_t minsp = 0xFFFF;
    for (; n < limit; n++) {
        avr_flashaddr_t pc = a->pc;
        uint16_t op = a->flash[pc] | (a->flash[pc + 1] << 8);
        // RJMP .-2 with I clear: the program's final halt loop.
        if (op == 0xCFFF && !a->sreg[S_I]) { status = "halt"; break; }
        int st = avr_run(a);
        uint16_t sp = a->data[0x5D] | (a->data[0x5E] << 8);
        if (sp < minsp) minsp = sp;
        if (st == cpu_Done || st == cpu_Crashed) { status = "crash"; break; }
    }
    printf("status=%s instr=%ld cycles=%llu minsp=0x%04X peek=", status, n,
           (unsigned long long)a->cycle, minsp);
    for (int i = 0; i < npeek; i++) printf("%02X", a->data[peeks[i]]);
    printf("\n");
    return 0;
}
