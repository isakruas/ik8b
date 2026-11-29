#include <stdint.h>
#include <avr/io.h>
#ifdef NOINL
#define F __attribute__((noinline)) static
#else
#define F static
#endif
#define OUT(v) do{ uint16_t _o=(v); GPIOR0=_o; GPIOR1=_o>>8; }while(0)
#define HALT() for(;;)
