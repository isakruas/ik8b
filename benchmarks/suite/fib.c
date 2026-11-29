#include "common.h"
F uint16_t fib(uint8_t n){uint16_t a=0,b=1;for(uint8_t i=0;i<n;i++){uint16_t t=a+b;a=b;b=t;}return a;}
int main(void){uint8_t s=GPIOR2;uint16_t acc=0;for(uint8_t k=0;k<40;k++)acc+=fib((k+s)&31);OUT(acc);HALT();}
