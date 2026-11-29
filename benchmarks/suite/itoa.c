#include "common.h"
F uint8_t digsum(uint16_t v,uint8_t*out){uint8_t s=0;for(uint8_t k=0;k<5;k++){uint8_t d=v%10;v/=10;out[k]='0'+d;s+=d;}return s;}
int main(void){uint8_t s=GPIOR2;static uint8_t buf[5];uint16_t acc=0;for(uint8_t k=0;k<24;k++){acc+=digsum((uint16_t)k*2731u+s,buf);acc+=buf[0];}OUT(acc);HALT();}
