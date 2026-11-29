#include "common.h"
F uint8_t sieve(uint8_t*c,uint8_t n){uint8_t cnt=0;for(uint8_t i=0;i<n;i++)c[i]=0;for(uint8_t i=2;i<n;i++){if(!c[i]){cnt++;for(uint16_t j=(uint16_t)i*i;j<n;j+=i)c[j]=1;}}return cnt;}
int main(void){uint8_t s=GPIOR2;static uint8_t c[250];OUT(sieve(c,250-(s&7)));HALT();}
