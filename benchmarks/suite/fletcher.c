#include "common.h"
F uint16_t fletcher16(const uint8_t*d,uint8_t n){uint16_t s1=0,s2=0;for(uint8_t i=0;i<n;i++){s1=(s1+d[i])%255;s2=(s2+s1)%255;}return (s2<<8)|s1;}
int main(void){uint8_t s=GPIOR2;static uint8_t a[64];for(uint8_t i=0;i<64;i++)a[i]=i*37+s;OUT(fletcher16(a,64));HALT();}
