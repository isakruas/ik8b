#include "common.h"
F uint16_t crc16(const uint8_t*d,uint16_t len){uint16_t crc=0xFFFF;for(uint16_t i=0;i<len;i++){crc^=d[i];for(uint8_t b=0;b<8;b++){uint16_t odd=crc&1;crc>>=1;if(odd)crc^=0xA001;}}return crc;}
int main(void){uint8_t s=GPIOR2;static uint8_t buf[64];for(uint8_t i=0;i<64;i++)buf[i]=i*37+s;OUT(crc16(buf,64));HALT();}
