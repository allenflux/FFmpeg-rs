#include <libavutil/adler32.h>
#include <libavutil/aes.h>
#include <libavutil/aes_ctr.h>
#include <libavutil/base64.h>
#include <libavutil/blowfish.h>
#include <libavutil/bprint.h>
#include <libavutil/camellia.h>
#include <libavutil/cast5.h>
#include <libavutil/crc.h>
#include <libavutil/des.h>
#include <libavutil/hash.h>
#include <libavutil/hmac.h>
#include <libavutil/lfg.h>
#include <libavutil/md5.h>
#include <libavutil/mem.h>
#include <libavutil/murmur3.h>
#include <libavutil/rc4.h>
#include <libavutil/ripemd.h>
#include <libavutil/sha.h>
#include <libavutil/sha512.h>
#include <libavutil/tea.h>
#include <libavutil/timecode.h>
#include <libavutil/twofish.h>
#include <libavutil/xtea.h>
#include <assert.h>
#include <stdio.h>
#include <string.h>

static void dump(const uint8_t *p,int n) {
    for(int i=0;i<n;i++) printf("%02x",p[i]);
    puts("");
}
#define BLOCK(name, init, func, count) do { \
    void *c=av_##name##_alloc();assert(c); int d=0; \
    for(d=0;d<2;d++){init;memcpy(iv,key,16); \
        func(c,buf,d?buf:input,count,iv,d); \
        if(!d){printf(#name " ");dump(buf,32);dump(iv,16);} \
    } assert(!memcmp(input,buf,32));av_free(c); \
}while(0)
int main(void){
    uint8_t input[269],key[44],iv[16],buf[512],result[512];
    for(int i=0;i<269;i++) input[i]=i*23+7;
    for(int i=0;i<44;i++) key[i]=i*3+2;
    for(int i=0;av_hash_names(i);i++){
        struct AVHashContext *c=NULL;
        assert(!av_hash_alloc(&c,av_hash_names(i)) && c);
        av_hash_init(c);
        av_hash_update(c,input,7);av_hash_update(c,input+7,262);
        av_hash_final_hex(c,buf,sizeof(buf));
        printf("%s %d %s\n",av_hash_get_name(c),av_hash_get_size(c),buf);
        av_hash_init(c);av_hash_update(c,input,269);av_hash_final_b64(c,result,sizeof(result));
        printf("%s\n",result);
        av_hash_init(c);av_hash_update(c,input,269);av_hash_final_hex(c,result,12);
        assert(!memcmp(result,buf,11)&&!result[11]);
        av_hash_freep(&c);assert(!c);
    }
    for(int i=0;i<6;i++){
        AVHMAC *h=av_hmac_alloc(i);assert(h);
        int n=av_hmac_calc(h,input,112,input+112,157,buf,sizeof(buf));assert(n>0);dump(buf,n);
        av_hmac_free(h);
    }
    for(int i=0;i<AV_CRC_MAX;i++) printf("%08x\n",av_crc(av_crc_get_table(i),123,input,269));
    AVCRC custom[257];assert(!av_crc_init(custom,0,16,0x1021,sizeof(custom)));
    assert(av_crc(custom,123,input,269)==av_crc(av_crc_get_table(AV_CRC_16_CCITT),123,input,269));
    AVLFG lfg;av_lfg_init(&lfg,12);for(int i=0;i<10;i++)printf("%08x ",av_lfg_get(&lfg));puts("");
    for(int i=0;i<8;i++){
        double pair[2];
        av_bmg_get(&lfg,pair);
        printf("%.8f %.8f\n",pair[0],pair[1]);
    }
    assert(!av_lfg_init_from_data(&lfg,input,269));for(int i=0;i<10;i++)printf("%08x ",av_lfg_get(&lfg));puts("");
    for(int len=0;len<=269;len++){
        assert(av_base64_encode((char*)buf,sizeof(buf),input,len));
        assert(av_base64_decode(result,(char*)buf,sizeof(result))==len&&!memcmp(input,result,len));
    }
    // 公共大小既供调用者自己分配，也必须与库分配的可写范围一致。
    printf("contexts %d %d %d %d %d\n",av_aes_size,av_camellia_size,av_twofish_size,av_cast5_size,av_tea_size);
    assert(av_aes_size==288 && av_camellia_size==280 && av_twofish_size==4276);
    assert(av_cast5_size==140 && av_tea_size==68);
    for(int bits=128;bits<=256;bits+=64){
        BLOCK(aes,assert(!av_aes_init(c,key,bits,d)),av_aes_crypt,2);
        BLOCK(camellia,assert(!av_camellia_init(c,key,bits)),av_camellia_crypt,2);
        BLOCK(twofish,assert(!av_twofish_init(c,key,bits)),av_twofish_crypt,2);
    }
    BLOCK(blowfish,av_blowfish_init(c,key,20),av_blowfish_crypt,4);
    BLOCK(cast5,assert(!av_cast5_init(c,key,128)),av_cast5_crypt2,4);
    BLOCK(des,assert(!av_des_init(c,key,192,d)),av_des_crypt,4);
    BLOCK(tea,av_tea_init(c,key,64),av_tea_crypt,4);
    BLOCK(xtea,av_xtea_init(c,key),av_xtea_crypt,4);
    BLOCK(xtea,av_xtea_le_init(c,key),av_xtea_le_crypt,4);
    BLOCK(rc4,assert(!av_rc4_init(c,key,128,d)),av_rc4_crypt,32);
    struct AVBlowfish *bl=av_blowfish_alloc();
    assert(bl);
    av_blowfish_init(bl,key,20);
    uint32_t left=123, right=456;
    av_blowfish_crypt_ecb(bl,&left,&right,0);
    printf("ecb %08x %08x\n",left,right);
    av_blowfish_crypt_ecb(bl,&left,&right,1);
    assert(left==123 && right==456);
    av_free(bl);
    struct AVCAST5 *cast=av_cast5_alloc();
    assert(cast && !av_cast5_init(cast,key,128));
    av_cast5_crypt(cast,buf,input,4,0);
    dump(buf,32);
    av_cast5_crypt(cast,buf,buf,4,1);
    assert(!memcmp(input,buf,32));
    av_free(cast);
    struct AVDES *des=av_des_alloc();
    assert(des && !av_des_init(des,key,192,0));
    av_des_mac(des,buf,input,4);
    dump(buf,8);
    av_free(des);
    struct AVAESCTR *a=av_aes_ctr_alloc();assert(a&&!av_aes_ctr_init(a,key));
    av_aes_ctr_set_random_iv(a);
    assert(!memcmp(av_aes_ctr_get_iv(a)+8,(uint8_t[8]){0},8));
    av_aes_ctr_set_iv(a,key);
    dump(av_aes_ctr_get_iv(a),16);
    av_aes_ctr_set_full_iv(a,key);av_aes_ctr_crypt(a,buf,input,3);av_aes_ctr_crypt(a,buf+3,input+3,42);
    dump(buf,45);dump(av_aes_ctr_get_iv(a),16);av_aes_ctr_increment_iv(a);dump(av_aes_ctr_get_iv(a),16);
    av_aes_ctr_free(a);
    AVBPrint bp;av_bprint_init(&bp,1,AV_BPRINT_SIZE_UNLIMITED);
    av_bprintf(&bp,"%s%04d","abc",73);av_bprint_chars(&bp,'x',1400);
    assert(bp.len==1407 && !memcmp(bp.str,"abc0073",7));
    char *s=NULL;assert(!av_bprint_finalize(&bp,&s)&&s&&strlen(s)==1407);av_free(s);
    av_bprint_init(&bp,0,5);av_bprintf(&bp,"%s","01234567");
    assert(bp.len==8&&bp.size==5&&!strcmp(bp.str,"0123"));av_bprint_finalize(&bp,NULL);
    for(int i=0;i<4;i++){
        AVRational rate=(AVRational[]){{30000,1001},{60000,1001},{50,1},{24,1}}[i];
        AVTimecode tc;assert(!av_timecode_init_from_string(&tc,rate,i<2?"01:02:03;04":"01:02:03:04",NULL));
        for(int f=-600;f<=18000;f+=1800){
            char str[AV_TIMECODE_STR_SIZE],str2[AV_TIMECODE_STR_SIZE];
            uint32_t v=av_timecode_get_smpte_from_framenum(&tc,f);
            printf("%d %08x %s %s\n",tc.start,v,av_timecode_make_string(&tc,str,f),av_timecode_make_smpte_tc_string2(str2,rate,v,0,0));
        }
    }
    return 0;
}
