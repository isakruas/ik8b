#include "common.h"
F uint16_t xs(uint16_t x){x^=x<<7;x^=x>>9;x^=x<<8;return x;}
int main(void){uint8_t s=GPIOR2;uint16_t x=1+s,acc=0;for(uint8_t k=0;k<200;k++){x=xs(x);acc+=x;}OUT(acc^x);HALT();}
