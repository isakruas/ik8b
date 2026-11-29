#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <simavr/sim_avr.h>
#include <simavr/sim_hex.h>
int main(int c,char**v){
  avr_t*a=avr_make_mcu_by_name(v[2]); if(!a){printf("nomcu\n");return 1;}
  avr_init(a); a->frequency=16000000;
  uint32_t sz,base; uint8_t*b=read_ihex_file(v[1],&sz,&base); if(!b){printf("nohex\n");return 1;}
  memcpy(a->flash+base,b,sz); a->codeend=a->flashend; a->pc=0; if(c>4) a->data[0x4B]=(uint8_t)strtol(v[4],0,0);
  uint32_t prev=0xffffffff; long n=0, lim=c>3?atol(v[3]):50000000;
  for(;n<lim;n++){ uint32_t pc=a->pc; if(pc==prev) break; prev=pc; int st=avr_run(a); if(st==cpu_Done||st==cpu_Crashed){printf("state %d\n",st);break;} }
  printf("cycles=%llu steps=%ld GPIOR0=0x%02X GPIOR1=0x%02X GPIOR2=0x%02X r16=0x%02X %s\n",(unsigned long long)a->cycle,n,a->data[0x3E],a->data[0x4A],a->data[0x4B],a->data[16], n>=lim?"LIMIT":"");
}
