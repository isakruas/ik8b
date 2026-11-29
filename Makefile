# Makefile for ik8b Rust compiler

.PHONY: all build compile test test-unit test-std test-interrupts benchmark clean

all: build

# Build the Rust compiler using a lightweight Docker container
build:
	@echo "Building ik8b Rust compiler via Docker..."
	docker run --rm -v "$(shell pwd):/volume" -w /volume rust:latest cargo build --release
	@-mv ./ik8b ./ik8b.old 2>/dev/null || true
	@cp target/release/ik8b ./ik8b
	@echo "=========================================================="
	@echo "Successfully built ik8b compiler! Binary located at ./ik8b"
	@echo "=========================================================="

# Compile the blink example to out.hex
compile:
	@echo "Compiling examples/demo_blink_modular.ik to out.hex..."
	./ik8b build examples/demo_blink_modular.ik -o out.hex

# Compare ik8b vs avr-gcc C vs hand asm using the built-in simulator (ik8b sim).
benchmark: build
	@$(MAKE) -C benchmarks build
	@$(MAKE) -C benchmarks compare

# Run every test suite: Rust unit tests, the language suite across all MCUs,
# and ISR/vector coverage.
test: test-unit test-std test-interrupts

# Run the automated language test suite across all supported MCUs.
# MCU list is derived from `ik8b --list-devices` (no external registry needed).
# Per test, the minimum SRAM is derived from compiler report output.
test-std: build
	@echo "=========================================================="
	@echo "Running Automated ik8b Test Suite across ALL fitting MCUs..."
	@echo "=========================================================="
	@table=$$(./ik8b --list-devices | tail -n +3 | awk 'NF>=6 { print $$2","$$1","$$3 }'); \
	total_mcus=$$(echo "$$table" | grep -c .); \
	echo "ik8b supports $$total_mcus MCU profiles."; \
	echo "=========================================================="; \
	fail=0; total_runs=0; \
	for f in `find tests -type f -name "test_*.ik" | sort`; do \
	  name=$$(basename $$f .ik); \
	  if [ "$$name" = "test_helper" ]; then continue; fi; \
	  suite_fail=0; ran=0; \
	  for row in $$table; do \
	    mcu=$$(echo $$row | cut -d, -f1); \
	    core=$$(echo $$row | cut -d, -f2); \
	    sram=$$(echo $$row | cut -d, -f3); \
	    [ -z "$$sram" ] && sram=0; \
	    if [ "$$name" = "test_ringbuf" ] && [ "$$core" = "AVRrc" ]; then continue; fi; \
	    tmp_src=$$(mktemp); \
	    echo "target $$mcu" > $$tmp_src; \
	    echo "" >> $$tmp_src; \
	    cat $$f >> $$tmp_src; \
	    hex=/tmp/$$name-$$mcu.hex; \
	    compile_out=$$(./ik8b run $$tmp_src -o $$hex --report 2>&1); \
	    compile_rc=$$?; \
	    fp=$$(echo "$$compile_out" | grep -o 'SRAM_BYTES=[0-9]*' | cut -d= -f2 | tail -n1); \
	    [ -z "$$fp" ] && fp=999; \
	    if [ "$$fp" -gt 0 ] && [ "$$sram" -eq 0 ]; then rm -f $$tmp_src $$hex; continue; fi; \
	     \
	    if [ $$compile_rc -ne 0 ]; then \
	      if echo "$$compile_out" | grep -q "Memory Error:"; then rm -f $$tmp_src $$hex; continue; fi; \
	      echo "  -> $$mcu: COMPILE FAIL. Error: $$compile_out"; suite_fail=1; rm -f $$tmp_src $$hex; continue; \
	    fi; \
	    out="$$compile_out"; \
	    rm -f $$tmp_src $$hex; \
	    ran=$$((ran+1)); total_runs=$$((total_runs+1)); \
	    if echo "$$out" | grep -q "DID NOT HALT"; then echo "  -> $$mcu ($$core,$$sram B): FAIL (did not halt -- hit instruction limit)"; suite_fail=1; continue; fi; \
	    r16=$$(echo "$$out" | grep -o 'R16 = 0x[0-9A-Fa-f]*' | awk '{print $$3}'); \
	    if [ "$$r16" != "0x01" ]; then echo "  -> $$mcu ($$core,$$sram B): FAIL (R16 = $$r16)"; suite_fail=1; fi; \
	  done; \
	  if [ $$suite_fail -eq 0 ]; then \
	    printf "%-28s ... PASS (%s MCUs)\n" "$$name" "$$ran"; \
	  else \
	    printf "%-28s ... FAIL\n" "$$name"; \
	    fail=$$((fail+1)); \
	  fi; \
	done; \
	echo "=========================================================="; \
	echo "Results: $$total_runs PASSED runs, $$fail FAILED test suites"; \
	echo "=========================================================="; \
	if [ $$fail -ne 0 ]; then exit 1; fi

# Run the Rust unit tests (compiler internals) via Docker. `test` runs this
# first; it can also be run on its own.
test-unit: build
	@echo "=========================================================="
	@echo "Running Rust unit tests (cargo test) ..."
	@echo "=========================================================="
	docker run --rm -v "$(shell pwd):/volume" -w /volume rust:latest cargo test --release

# Validate ISR/vector binding coverage for all devices in src/vectors.rs, then
# run the interrupt-driven programs in tests/interrupts.
test-interrupts: build
	@tests/test_interrupt_vectors.sh
	@tests/interrupts/run.sh

# Clean cargo build artifacts and test HEX files
clean:
	@echo "Cleaning Cargo build artifacts..."
	docker run --rm -v "$(shell pwd):/volume" -w /volume rust:latest cargo clean
	rm -f ik8b out.hex tests/*.hex
