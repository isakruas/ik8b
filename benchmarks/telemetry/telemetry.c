/*
 * telemetry.c — embedded telemetry ground station (C reference version)
 * =======================================================================
 *
 * Stress program comparing the ik8b compiler with avr-gcc. It is the same
 * application as telemetry.ik, algorithm for algorithm, written in C the way
 * an experienced AVR programmer would: 8-bit types wherever they fit, state
 * in static structures, walking pointers, no needless integer promotions and
 * no 'volatile' outside the I/O registers.
 *
 * What the program does (a miniature ground station):
 *
 *   1. PRODUCER  a 16-bit linear congruential generator, seeded from an I/O
 *                register (GPIOR2, opaque to the compiler), builds radio
 *                frames in a 256-byte ring buffer: line noise, fake headers,
 *                valid frames and frames with one bit flipped after the CRC.
 *
 *        frame:  0xA5 | LEN (1..19) | TYPE | PAYLOAD[LEN] | CRC_H | CRC_L
 *        CRC:    CRC-16/CCITT-FALSE (poly 0x1021, init 0xFFFF) over LEN,
 *                TYPE and PAYLOAD, computed bit by bit.
 *
 *   2. PARSER    a byte-at-a-time state machine (6 states) that hunts for the
 *                sync byte, validates the length, recomputes the CRC and
 *                delivers the frame. Its state persists across bursts, so a
 *                false sync inside the noise can swallow the next frame, as
 *                on a real radio link.
 *
 *   3. DISPATCH  TYPE indexes a table of function pointers:
 *        0  statistics: copy the payload, sort it with a recursive
 *           quicksort, return median, range and an order-weighted sum;
 *        1  stack virtual machine (i16, 8 slots, 8 opcodes, including
 *           signed divide/remainder, with a fault counter);
 *        2  DSP: signed fixed-point 2-pole IIR filter with energy, peak
 *           and zero crossings;
 *        3  math: bitwise integer square root and recursive GCD (Euclid)
 *           over 16-bit words;
 *        4  Fletcher-16 checksum (modulo 255);
 *        5  unknown type (counted, not dispatched).
 *
 *   4. SUMMARY   every result goes into a digest (h = h*31 + r + type). At
 *                the end a function with seven 16-bit arguments (more than
 *                fit in argument registers, so part goes on the stack) mixes
 *                the digest, the counters and the final generator state.
 *                The 16 bits leave through GPIOR0 (low) and GPIOR1 (high).
 *
 * The file builds for the AVR (avr-gcc) and for the host (gcc), which gives an
 * oracle independent of both AVR compilers: the value printed on the host must
 * match what the simulator reads from GPIOR0/GPIOR1.
 *
 * Arithmetic: every signed computation that may overflow is done in uint16_t
 * and converted back (two's complement, well defined in gcc), so there is no
 * undefined behaviour for the optimizer to exploit.
 */
#include <stdint.h>

#ifdef __AVR__
#include <avr/io.h>
#define SEED()  GPIOR2
#define OUT(v)  do { uint16_t o_ = (v); GPIOR0 = (uint8_t)o_; GPIOR1 = (uint8_t)(o_ >> 8); } while (0)
#define HALT()  for (;;)
#else
#include <stdio.h>
#include <stdlib.h>
static uint8_t host_seed;
#define SEED()  host_seed
#define OUT(v)  printf("%04X\n", (unsigned)(uint16_t)(v))
#define HALT()  return 0
#endif

#define NFRAMES  48      /* frames produced                          */
#define MAXLEN   19      /* largest payload the parser accepts       */
#define SYNC     0xA5
#define NTYPES   5       /* types with a handler; 5 is unknown       */

/* ------------------------------------------------------------------ */
/* Pseudo-random generator: 16-bit LCG, returns the high byte.        */
/* ------------------------------------------------------------------ */
static uint16_t rng;

static inline uint8_t rnd8(void)
{
    rng = (uint16_t)(rng * 0x6255u + 0x3619u);
    return (uint8_t)(rng >> 8);
}

/* ------------------------------------------------------------------ */
/* CRC-16/CCITT-FALSE, one byte, bit by bit (no table: 0 B of RAM).   */
/* ------------------------------------------------------------------ */
static uint16_t crc_byte(uint16_t crc, uint8_t b)
{
    crc ^= (uint16_t)b << 8;
    for (uint8_t i = 0; i < 8; i++)
        crc = (crc & 0x8000u) ? (uint16_t)((crc << 1) ^ 0x1021u) : (uint16_t)(crc << 1);
    return crc;
}

/* ------------------------------------------------------------------ */
/* 256-byte ring buffer: 8-bit indices wrap around by themselves.     */
/* ------------------------------------------------------------------ */
static uint8_t ring[256];
static uint8_t head, tail;

static inline void put(uint8_t b) { ring[head++] = b; }

/* Producer: noise, maybe a fake header, and one frame. */
static void emit_frame(void)
{
    uint8_t n = rnd8() & 3;                 /* 0..3 noise bytes        */
    while (n--) put(rnd8());

    if ((rnd8() & 15) == 0) {               /* header with a bad LEN   */
        put(SYNC);
        put(0xFF);
    }

    uint8_t len  = (uint8_t)((rnd8() & 15) + 4);   /* 4..19 */
    uint8_t type = rnd8() % 6;                     /* 0..5  */
    uint8_t bad  = (rnd8() & 7) == 0;              /* ~1/8 corrupted */
    uint8_t mid  = len >> 1;

    put(SYNC); put(len); put(type);
    uint16_t crc = crc_byte(crc_byte(0xFFFF, len), type);
    for (uint8_t i = 0; i < len; i++) {
        uint8_t b = rnd8();
        crc = crc_byte(crc, b);
        if (bad && i == mid) b ^= 0x10;     /* error after the CRC     */
        put(b);
    }
    put((uint8_t)(crc >> 8));
    put((uint8_t)crc);
}

/* ------------------------------------------------------------------ */
/* Parser: byte-at-a-time state machine.                              */
/* ------------------------------------------------------------------ */
enum { S_HUNT, S_LEN, S_TYPE, S_PAY, S_CRCH, S_CRCL };

static struct {
    uint8_t  st, len, type, idx;
    uint16_t crc, rx;
    uint8_t  buf[MAXLEN + 1];
} ps;

static uint16_t n_ok, n_crc, n_len, n_unk;

/* Returns 0, or 1 + type when a valid frame with a handler arrived. */
static uint8_t feed(uint8_t b)
{
    switch (ps.st) {
    case S_HUNT:
        if (b == SYNC) ps.st = S_LEN;
        break;
    case S_LEN:
        if ((uint8_t)(b - 1) < MAXLEN) {    /* 1..19 in one compare   */
            ps.len = b;
            ps.crc = crc_byte(0xFFFF, b);
            ps.st  = S_TYPE;
        } else {
            n_len++;
            ps.st = S_HUNT;
        }
        break;
    case S_TYPE:
        ps.type = b;
        ps.crc  = crc_byte(ps.crc, b);
        ps.idx  = 0;
        ps.st   = S_PAY;
        break;
    case S_PAY:
        ps.buf[ps.idx++] = b;
        ps.crc = crc_byte(ps.crc, b);
        if (ps.idx == ps.len) ps.st = S_CRCH;
        break;
    case S_CRCH:
        ps.rx = (uint16_t)b << 8;
        ps.st = S_CRCL;
        break;
    default: /* S_CRCL */
        ps.st = S_HUNT;
        if ((ps.rx | b) != ps.crc) { n_crc++; break; }
        if (ps.type >= NTYPES)     { n_unk++; break; }
        n_ok++;
        return (uint8_t)(ps.type + 1);
    }
    return 0;
}

/* ------------------------------------------------------------------ */
/* Handler 0: statistics with a recursive (Lomuto) quicksort.         */
/* ------------------------------------------------------------------ */
static void qsort8(uint8_t *a, uint8_t lo, uint8_t hi)   /* [lo, hi) */
{
    if ((uint8_t)(hi - lo) < 2) return;
    uint8_t last  = hi - 1;
    uint8_t pivot = a[last];
    uint8_t i = lo;
    for (uint8_t j = lo; j < last; j++) {
        uint8_t x = a[j];
        if (x < pivot) { a[j] = a[i]; a[i] = x; i++; }
    }
    a[last] = a[i];
    a[i] = pivot;
    qsort8(a, lo, i);
    qsort8(a, i + 1, hi);
}

static uint16_t h_stats(const uint8_t *d, uint8_t n)
{
    uint8_t t[MAXLEN + 1];
    for (uint8_t i = 0; i < n; i++) t[i] = d[i];
    qsort8(t, 0, n);
    uint16_t w = 0;                       /* checks the whole order    */
    for (uint8_t i = 0; i < n; i++) w += (uint16_t)t[i] * (uint8_t)(i + 1);
    uint16_t med   = t[n >> 1];
    uint16_t range = (uint8_t)(t[n - 1] - t[0]);
    return w ^ (uint16_t)((med << 8) + range);
}

/* ------------------------------------------------------------------ */
/* Handler 1: stack virtual machine.                                  */
/*   op = b & 7, arg = b >> 3                                          */
/*   0 PUSH arg | 1 ADD | 2 SUB | 3 MUL | 4 DUP | 5 SWAP               */
/*   6 DIVMOD (a b -> a/b a%b, signed) | 7 NEG                         */
/* An operation without enough operands (or a divide by zero) faults. */
/* ------------------------------------------------------------------ */
static uint16_t h_vm(const uint8_t *d, uint8_t n)
{
    int16_t s[8];
    uint8_t sp = 0, faults = 0;
    for (uint8_t i = 0; i < n; i++) {
        uint8_t b = d[i];
        int16_t *t = &s[sp];              /* t[-1] = top, t[-2] = below */
        switch (b & 7) {
        case 0:
            if (sp < 8) { *t = b >> 3; sp++; } else faults++;
            break;
        case 1:
            if (sp >= 2) { t[-2] = (int16_t)((uint16_t)t[-2] + (uint16_t)t[-1]); sp--; } else faults++;
            break;
        case 2:
            if (sp >= 2) { t[-2] = (int16_t)((uint16_t)t[-2] - (uint16_t)t[-1]); sp--; } else faults++;
            break;
        case 3:
            if (sp >= 2) { t[-2] = (int16_t)((uint16_t)t[-2] * (uint16_t)t[-1]); sp--; } else faults++;
            break;
        case 4:
            if (sp >= 1 && sp < 8) { *t = t[-1]; sp++; } else faults++;
            break;
        case 5:
            if (sp >= 2) { int16_t x = t[-1]; t[-1] = t[-2]; t[-2] = x; } else faults++;
            break;
        case 6:
            if (sp >= 2) {
                int16_t a = t[-2], c = t[-1];
                if (c == -1)      { t[-2] = (int16_t)(0u - (uint16_t)a); t[-1] = 0; }
                else if (c != 0)  { t[-2] = a / c; t[-1] = a % c; }
                else              faults++;
            } else faults++;
            break;
        default:
            if (sp >= 1) t[-1] = (int16_t)(0u - (uint16_t)t[-1]); else faults++;
            break;
        }
    }
    uint16_t top = sp ? (uint16_t)s[sp - 1] : 0;
    return (uint16_t)(top + ((uint16_t)sp << 12) + ((uint16_t)faults << 8));
}

/* ------------------------------------------------------------------ */
/* Handler 2: 2-pole IIR filter, fixed point /16.                      */
/*   y = (4x + 20 y1 - 8 y2) / 16     (poles at r = 0.707; DC gain 1)   */
/* Fits 16 bits with room to spare: |x| <= 128, |y| stays below ~400.  */
/* ------------------------------------------------------------------ */
static uint16_t h_dsp(const uint8_t *d, uint8_t n)
{
    int16_t y1 = 0, y2 = 0, peak = 0, energy = 0;
    uint8_t zc = 0, pneg = 0;
    for (uint8_t i = 0; i < n; i++) {
        int16_t x = (int16_t)d[i] - 128;
        int16_t y = (int16_t)(x * 4 + y1 * 20 - y2 * 8) / 16;
        y2 = y1;
        y1 = y;
        int16_t ay = y < 0 ? -y : y;
        energy += ay;
        if (ay > peak) peak = ay;
        uint8_t neg = y < 0;
        if (neg != pneg) zc++;
        pneg = neg;
    }
    return (uint16_t)(((uint16_t)energy + ((uint16_t)zc << 8)) ^ (uint16_t)peak);
}

/* ------------------------------------------------------------------ */
/* Handler 3: integer square root (bitwise) and recursive GCD.         */
/* ------------------------------------------------------------------ */
static uint8_t isqrt16(uint16_t v)
{
    uint16_t res = 0, bit = 1u << 14;
    for (uint8_t k = 0; k < 8; k++) {
        uint16_t t = res + bit;
        if (v >= t) { v -= t; res = (res >> 1) + bit; }
        else          res >>= 1;
        bit >>= 2;
    }
    return (uint8_t)res;
}

static uint16_t gcd16(uint16_t a, uint16_t b)
{
    return b == 0 ? a : gcd16(b, a % b);
}

static uint16_t h_math(const uint8_t *d, uint8_t n)
{
    uint16_t acc = 0, gx = 0, prev = 360;
    for (uint8_t i = 0, m = n >> 1; i < m; i++, d += 2) {
        uint16_t v = ((uint16_t)d[0] << 8) | d[1];
        acc += isqrt16(v);
        gx ^= gcd16(v, prev);
        prev = v;
    }
    return (uint16_t)((acc << 4) ^ gx);
}

/* ------------------------------------------------------------------ */
/* Handler 4: Fletcher-16.                                            */
/* ------------------------------------------------------------------ */
static uint16_t h_fletcher(const uint8_t *d, uint8_t n)
{
    uint8_t s1 = 0, s2 = 0;
    for (uint8_t i = 0; i < n; i++) {
        s1 = (uint8_t)(((uint16_t)s1 + d[i]) % 255);
        s2 = (uint8_t)(((uint16_t)s2 + s1) % 255);
    }
    return (uint16_t)(((uint16_t)s2 << 8) | s1);
}

typedef uint16_t (*handler_t)(const uint8_t *, uint8_t);
static handler_t const handlers[NTYPES] = { h_stats, h_vm, h_dsp, h_math, h_fletcher };

/* ------------------------------------------------------------------ */
/* Final mix: seven 16-bit arguments (14 bytes) do not fit in the      */
/* argument registers; the ABI passes part of them on the stack.       */
/* ------------------------------------------------------------------ */
static uint16_t mix7(uint16_t a, uint16_t b, uint16_t c, uint16_t d,
                     uint16_t e, uint16_t f, uint16_t g)
{
    uint16_t l = (uint16_t)((a ^ (uint16_t)(b * 3u)) + c * 5u - d);
    uint16_t r = (uint16_t)(e * 7u + f * 11u + g);
    return l ^ r;
}

int main(int argc, char **argv)
{
#ifndef __AVR__
    host_seed = argc > 1 ? (uint8_t)strtol(argv[1], 0, 0) : 0;
#else
    (void)argc; (void)argv;
#endif
    uint8_t s = SEED();
    rng = (uint16_t)(0xACE1u ^ ((uint16_t)s * 257u));
    uint16_t digest = 0;

    for (uint8_t k = 0; k < NFRAMES; k++) {
        emit_frame();
        while (tail != head) {
            uint8_t ev = feed(ring[tail++]);
            if (ev) {
                uint8_t type = ev - 1;
                uint16_t r = handlers[type](ps.buf, ps.len);
                digest = (uint16_t)(digest * 31u + r + type);
            }
        }
    }

    OUT(mix7(digest, n_ok, n_crc, n_len, n_unk, ps.st, rng));
    HALT();
}
