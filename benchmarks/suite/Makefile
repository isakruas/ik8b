# ik8b vs avr-gcc benchmark suite. Usage: see README.md in this directory.
# Needs: avr-gcc, avr-libc, simavr headers/library (libsimavr-dev), libelf.
IK8B ?= ../../target/release/ik8b
.PHONY: all run clean
all: run
simavr_run: simavr_run.c
	$(CC) -O2 $< -o $@ -lsimavr -lelf
run: simavr_run
	python3 bench.py --ik $(IK8B) $(if $(IK8B_OLD),--ik-old $(IK8B_OLD)) --md results.md --rst results.rst
clean:
	rm -f simavr_run results.md results.rst
