#include "common.h"
F void sort(uint8_t*a,uint8_t n){for(uint8_t i=0;i<n;i++)for(uint8_t j=1;j<n;j++){uint8_t x=a[j-1],y=a[j];if(x>y){a[j-1]=y;a[j]=x;}}}
int main(void){uint8_t s=GPIOR2;static uint8_t a[48];for(uint8_t i=0;i<48;i++)a[i]=i*37+s;sort(a,48);OUT(a[0]+a[47]*3+a[23]*7);HALT();}
