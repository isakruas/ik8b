#include "common.h"
F uint16_t popc(const uint8_t*d,uint8_t n){uint16_t t=0;for(uint8_t i=0;i<n;i++){uint8_t v=d[i];for(uint8_t b=0;b<8;b++){t+=v&1;v>>=1;}}return t;}
int main(void){uint8_t s=GPIOR2;static uint8_t a[64];for(uint8_t i=0;i<64;i++)a[i]=i*37+s;OUT(popc(a,64));HALT();}
