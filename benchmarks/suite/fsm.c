#include "common.h"
/* tokenizer: counts numbers, words and sums digits over a pseudo-random byte stream */
F uint16_t fsm(const uint8_t*d,uint8_t n){uint8_t st=0;uint16_t nums=0,words=0,dig=0;
 for(uint8_t i=0;i<n;i++){uint8_t c=d[i]&63;uint8_t cls=c<10?1:(c<36?2:0);
  switch(st){case 0: if(cls==1){st=1;nums++;dig+=c;} else if(cls==2){st=2;words++;} break;
   case 1: if(cls==1)dig+=c; else if(cls==2){st=2;words++;} else st=0; break;
   default: if(cls==1){st=1;nums++;dig+=c;} else if(cls==0) st=0; break;}}
 return nums*256+words+dig;}
int main(void){uint8_t s=GPIOR2;static uint8_t a[128];uint8_t x=s|1;for(uint8_t i=0;i<128;i++){x=x*5+17;a[i]=x;}OUT(fsm(a,128));HALT();}
