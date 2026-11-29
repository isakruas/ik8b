#include "common.h"
F void mm(const uint8_t*a,const uint8_t*b,uint16_t*c){for(uint8_t i=0;i<6;i++)for(uint8_t j=0;j<6;j++){uint16_t s=0;for(uint8_t k=0;k<6;k++)s+=(uint16_t)a[i*6+k]*b[k*6+j];c[i*6+j]=s;}}
int main(void){uint8_t s=GPIOR2;static uint8_t a[36],b[36];static uint16_t c[36];for(uint8_t i=0;i<36;i++){a[i]=i*7+s;b[i]=i*11+3;}mm(a,b,c);uint16_t acc=0;for(uint8_t i=0;i<36;i++)acc^=c[i]+i;OUT(acc);HALT();}
