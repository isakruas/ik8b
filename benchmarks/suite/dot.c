#include "common.h"
F uint16_t dot(const uint8_t*a,const uint8_t*b,uint8_t n){uint16_t s=0;for(uint8_t i=0;i<n;i++)s+=(uint16_t)a[i]*b[i];return s;}
int main(void){uint8_t s=GPIOR2;static uint8_t a[64],b[64];for(uint8_t i=0;i<64;i++){a[i]=i*37+s;b[i]=i*13+5;}OUT(dot(a,b,64));HALT();}
