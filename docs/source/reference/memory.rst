============
Memory model
============

The AVR is a Harvard-architecture machine with three distinct address spaces.
ik makes those spaces explicit in the language: a value's **storage space** is
declared up front and is part of how the compiler accesses it. There is no heap
and no automatic memory management; all storage is statically placed.

The three storage spaces
========================

============ ============================================================
Keyword      Space
============ ============================================================
``ram``      SRAM — fast, volatile read/write data and the stack.
``eeprom``   On-chip EEPROM — small, byte-addressable, non-volatile.
``flash``    Program memory — large, non-volatile, read-only at run time.
============ ============================================================

Choosing the space is a real decision: SRAM is scarce (often a few hundred to a
few thousand bytes — see :doc:`/toolchain/devices`), EEPROM survives power loss
but is slow to write and wears out, and Flash is plentiful but read-only while
the program runs. The compiler emits the correct access sequence for each space
(a plain load/store for SRAM, the EEPROM access protocol, or an ``LPM`` from
Flash), and it tracks the space in pointer types so a flash pointer is never
dereferenced as if it were SRAM.

.. admonition:: Per-core support

   Not every space is available on every core family (see
   :doc:`/toolchain/devices`):

   * ``eeprom`` storage uses the classic ``EECR``/``EEAR``/``EEDR`` access
     protocol, at each part's own register addresses, and is supported on the
     classic cores (``AVRe``/``AVRe+``) only. On ``AVRxt``, ``AVRxm``, and
     ``AVRrc`` targets an ``eeprom`` declaration is rejected at compile time
     (see `EEPROM variables`_).
   * ``flash`` data reads use the ``LPM`` instruction, which the reduced
     ``AVRrc`` core does not have; ``flash`` declarations are rejected on
     ``AVRrc`` targets.

Scalar declarations
===================

A scalar (or array) variable is declared as::

   <space> <mut|imut> $name : <type> [ "[" <len> "]" ] = <init>

.. code-block:: text

   ram    mut  $counter: u8       = 0
   ram    imut $limit:   u16      = 1000
   eeprom mut  $boot_count: u16   = 0
   flash  imut $sine_lut: u8[256] = 0
   ram    mut  $buffer:  u8[64]   = 0

* The **space** comes first and is mandatory.
* **Mutability** is ``mut`` (read/write) or ``imut`` (write-once / immutable).
* The **type** is a primitive type or a function type (``fn(...)``); pointer and
  string variables use their own declaration forms below.
* An optional ``[len]`` makes it an array; the single initialiser fills all
  elements.
* The initialiser is mandatory.

A declaration inside a function body is a local of that function. The same
forms are allowed at file scope, see `File-scope variables`_ below.

.. _file-scope-variables:

File-scope variables
====================

A ``ram`` or ``flash`` declaration written outside any function declares one
object shared by every function and ISR in the program:

.. code-block:: text

   ram mut   $ticks:  u16   = 0       # written by an ISR, read by @main
   ram mut   $log:    u8[8] = 0
   ram imut  $limit:  u8    = 200
   ram mut   $handler: fn(u8) -> u8 = &@default_handler
   flash imut $gamma: u8[4] = 0x40    # read-only table in program memory

* A RAM variable gets a fixed SRAM address. Startup clears that storage, and the
  initialiser is stored when ``@main`` starts, before its first statement (so a
  zero initialiser costs nothing). A flash variable's bytes are part of the
  program image.
* The initialiser must be a compile-time constant (a literal, a negated literal,
  a value ``const``) or ``&@function``. As for locals, an array initialiser
  fills every element.
* Every read and every write is a real memory access: the compiler never keeps
  a file-scope variable in a register across statements, calls or loop
  iterations. A value an ISR stores is therefore seen by the next read in
  ``@main`` (the same guarantee C gives a ``volatile`` object). A multi-byte
  value can still be torn by an interrupt that fires between its byte
  accesses; see :doc:`interrupts`.
* The name is visible in every function. A parameter or local cannot reuse it,
  and two file-scope variables cannot share a name.
* ``eeprom`` and ``str`` variables are not allowed at file scope. Declare those
  inside a function.

EEPROM variables
================

An ``eeprom`` variable lives in the EEPROM, and every read or write of it is
an EEPROM access. It has static storage: each declaration names one fixed
EEPROM location, wherever in the program it appears.

.. code-block:: text

   @count_boot() -> u16 {
       eeprom mut $boots: u16 = 0   # 0 is programmed with the chip, once
       1 ->+ $boots                 # survives resets and power cycles
       return $boots
   }

* The initialiser must be a compile-time constant. It is the value the
  variable holds when the chip is programmed: the compiler writes it to the
  ``.eep`` image next to the HEX (see :doc:`/toolchain/cli`). Running the
  declaration stores nothing, so the value written last is what the next run,
  call or loop iteration reads.
* Arrays (``eeprom mut $log: u8[16] = 0``), run-time indices and
  ``eeprom ptr`` pointers work as for RAM. Each element access is a separate
  EEPROM operation.
* A write waits for the previous one to finish and keeps interrupts disabled
  only for the two-instruction ``EEMPE``/``EEPE`` sequence the hardware
  requires. An EEPROM write takes milliseconds on real hardware; the built-in
  simulator completes it in a few cycles.
* EEPROM variables need a classic EEPROM controller (``AVRe``/``AVRe+``);
  other cores reject them, and a program whose EEPROM variables do not fit
  the device's EEPROM is rejected at build time.

Pointer declarations
====================

A pointer declaration leads with the space the pointer **points into**, the
``ptr`` keyword, the pointee type, the name, and an initialiser:

.. code-block:: text

   ram mut $value: u8 = 7
   ram ptr u8 $p = &$value          # points into SRAM

   flash imut $tbl: u8[4] = 0
   flash ptr u8 $fp = &$tbl[0]      # points into program memory

The pointer variable always lives in SRAM; the leading space describes its
*target*. Read and write through it with the ``*`` dereference operator:

.. code-block:: text

   $value -> *$p          # store through the pointer
   ram imut $x: u8 = *$p  # load through the pointer

Pointer arithmetic works in element units and is commonly used to walk buffers:

.. code-block:: text

   *($p + 1) -> $next     # the element after *$p

The offset counts elements, not bytes: on a ``ptr ram u16``, ``$p + 1`` is two
bytes past ``$p``.

A pointer can also be indexed like an array: ``$p[i]`` is ``*($p + i)``. The
element is the pointee type, it is read from the space the pointer points into,
and the base is the address the pointer holds (not the pointer variable's own
storage):

.. code-block:: text

   ram mut $buf: u16[4] = 0
   ram ptr u16 $q = &$buf[1]
   0x1234 -> $q[2]                 # writes $buf[3]

Where flash data lives
======================

Flash tables and ``flash str`` bytes are placed right after the interrupt
vector table and the startup code, ahead of every function, because ``LPM``
(and therefore a flash pointer) reaches only the first 64 KB of program memory.
A program whose flash data would still end beyond 64 KB is rejected at build
time rather than read through a truncated address. Likewise, a function pointer
is a 16-bit word address, so a function whose address is taken must lie in the
first 128 KB; the build fails otherwise.

String declarations
===================

A string declaration uses the ``str`` keyword and a space of either ``ram`` or
``flash``:

.. code-block:: text

   ram   str $greeting = "hello"     # mutable copy in SRAM
   flash str $banner   = "ik\n"    # stored in program memory

* ``ram str`` places a writable, NUL-terminated copy in SRAM. This is the form
  the string library consumes (its parameters are typed ``str ram``).
* ``flash str`` stores the bytes in program memory. Use
  :func:`@memcpy_P <memcpy_P>` to copy a flash string into an SRAM buffer when a
  function needs ``str ram``.

The library functions that work on strings are documented in
:doc:`/library/string`, :doc:`/library/conv`, and :doc:`/library/mem`.

Register aliases
================

Memory-mapped peripheral registers are reached through **register aliases**,
declared at top level with ``const`` and the ``%`` sigil:

.. code-block:: text

   const %PORTB: u16 = 0x0025
   const %DDRB:  u16 = 0x0024

The value is the register's I/O data-space address for the current ``target``.
Once declared, a ``%`` alias is read and written like any other location:

.. code-block:: text

   0x20 -> %PORTB                 # write
   ram imut $pins: u8 = %PORTB    # read

Most programs do not declare these by hand; the peripheral modules in the
standard library declare the aliases they need inside ``? target == ...`` blocks
so the right address is used for every supported device.

Value constants
===============

``const`` **without** the ``%`` sigil declares a plain compile-time *value*
constant — a bit mask, a command word, a feature flag — rather than a memory
address:

.. code-block:: text

   const TWINT_BIT: u8  = 0x80
   const SPI_ENABLE: u8 = 0x51

A reference to such a name folds directly to its immediate value, so it
generates no load:

.. code-block:: text

   ? ($status & TWINT_BIT) != 0 { ... }   # ANDI with 0x80, not a memory read

The distinction is exactly the sigil: ``%NAME`` is *the register at that
address* (read/written at run time), while ``NAME`` is *the constant value*
itself. Use ``%`` for peripheral registers and bare ``const`` for masks and
command/configuration words. The standard-library peripheral modules follow
this split (e.g. ``%TWI0_CTRL_REG`` is a register, ``TWI0_INT_MASK`` is a value).

No heap, no hidden copies
=========================

There is no dynamic allocation in ik. Every byte of data has a statically
known home: a file-scope variable, a function-local in SRAM, EEPROM, or Flash. Library
functions never allocate on your behalf — when one needs a buffer, you pass a
pointer to storage you declared. This keeps memory use exact and analysable,
which is what the ``--report`` build option measures (see
:doc:`/toolchain/cli`).
