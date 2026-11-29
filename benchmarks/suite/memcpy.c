#include "common.h"
F void cpy(uint8_t*d,const uint8_t*s,uint8_t n){for(uint8_t i=0;i<n;i++)d[i]=s[i];}
int main(void){uint8_t s=GPIOR2;static uint8_t a[100],b[100];for(uint8_t i=0;i<100;i++)a[i]=i+s;for(uint8_t r=0;r<10;r++){cpy(b,a,100);cpy(a,b,100);a[r]+=r;}uint16_t acc=0;for(uint8_t i=0;i<100;i++)acc+=a[i]^b[i];OUT(acc);HALT();}
