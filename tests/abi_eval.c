/* 使用一份 C 客户端对照 libavutil 9.1.git 和 Rust 实现，覆盖求值状态和失败路径。 */
#include <assert.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <math.h>
#include <time.h>
#include <libavutil/avstring.h>
#include <libavutil/bprint.h>
#include <libavutil/eval.h>
#include <libavutil/log.h>
#include <libavutil/parseutils.h>
#include <libavutil/mem.h>

static double shift(void *opaque,double x){return x+*(double *)opaque;}
static double scale(void *opaque,double x,double y){return x*y+*(double *)opaque;}
static void expressions(void){
    const char *names[]={"a","b",NULL},*one[]={"shift",NULL},*two[]={"scale",NULL};
    double (*f1[])(void *,double)={shift,NULL};
    double (*f2[])(void *,double,double)={scale,NULL};
    double variables[]={2,3},bias=4;
    AVExpr *expr=NULL;
    assert(!av_expr_parse(&expr,"st(0,ld(0)+1);shift(a)+scale(a,b)+ld(0)",names,one,f1,two,f2,0,NULL));
    unsigned vars[2]={0},funcs[2]={0};
    assert(!av_expr_count_vars(expr,vars,2) && vars[0]==2 && vars[1]==1);
    assert(!av_expr_count_func(expr,funcs,1,1) && funcs[0]==1);
    assert(!av_expr_count_func(expr,funcs+1,1,2) && funcs[1]==1);
    assert(av_expr_eval(expr,variables,&bias)==17);
    assert(av_expr_eval(expr,variables,&bias)==18);
    av_expr_free(expr);
    const char *cases[]={
        "-2^2+4^2^0.5","1+2*3-4/2","PI+E+PHI+QP2LAMBDA","sin(PI/2)+sqrt(4)",
        "if(0,1/0,5)","ifnot(0,23)","between(3,1,9)*clip(20,0,8)",
        "st(0,0);while(lt(ld(0),5),st(0,ld(0)+1));ld(0)",
        "taylor(1,1)","root(ld(0)*ld(0)-2,5)","st(1,13);random(1);randomi(1,2,8)",
        "exp(log(2))+pow(2,-2)","mod(-5,3)+hypot(3,4)","max(3,1)+min(8,9)",
        "gcd(10,15)+bitand(7,3)+bitor(4,1)","lerp(3,8,0.5)","-6dB","1MiB+1k",
        "isinf(1/0)+isnan(0/0)","atan2(1,1)+gauss(1)+squish(0)",
        "1+","unknown(1)","sin(1,2)","0/0","sqrt(-1)",NULL
    };
    for(int i=0;cases[i];i++){
        double v=0;int ret=av_expr_parse_and_eval(&v,cases[i],NULL,NULL,NULL,NULL,NULL,NULL,NULL,0,NULL);
        if(i<20){assert(!ret);printf("%s=%.9f\n",cases[i],v);}
        else{assert(ret<0 && isnan(v));printf("%s=error\n",cases[i]);}
    }
    char *tail=NULL;
    assert(av_strtod("1.5MiBtail",&tail)==12582912 && !strcmp(tail,"tail"));
    assert(av_strtod("0x1F!",&tail)==31 && *tail=='!');
    AVRational rate;
    assert(!av_parse_ratio(&rate,"16:12",1000,0,NULL) && rate.num==4 && rate.den==3);
    assert(!av_parse_video_rate(&rate,"ntsc") && rate.num==30000 && rate.den==1001);
    assert(!av_parse_video_rate(&rate,"24000/1001") && rate.num==24000 && rate.den==1001);
    assert(av_parse_video_rate(&rate,"-1")<0);
}
static void dates(void){
    struct tm tm={0};
    const char *end=av_small_strptime("2024 February 29 01:02:03Z","%Y %B %d %T",&tm);
    assert(end && *end=='Z' && av_timegm(&tm)==1709168523);
    AVBPrint b;char *result=NULL;
    av_bprint_init(&b,0,AV_BPRINT_SIZE_UNLIMITED);
    av_bprint_strftime(&b,"%Y-%m-%dT%H:%M:%S %% %b",&tm);
    assert(!av_bprint_finalize(&b,&result));
    assert(!strcmp(result,"2024-02-29T01:02:03 % Feb"));av_free(result);
    const char *times[]={"1.23456789","-01:02:03.4","12:34.5","12.5ms","75us","330:01:01","60:60",
        "9223372036854775808","1970-01-01T00:00:00Z","20240229T010203.4+02:00","1999-12-31 23:59:59-0530",
        "2023-99-99T20:10:50Z",NULL};
    for(int i=0;times[i];i++){
        int64_t value=0;int status=av_parse_time(&value,times[i],i<8);
        assert((i==6 || i==7 || i==11)?status<0 && value==INT64_MIN:!status);
        printf("%s %d %lld\n",times[i],status,(long long)value);
    }
}
static void scanning(void){
    int channels=0,read=0;
    char label[32]={0};
    assert(av_sscanf("2 channels (FL+FR)", "%d channels (%31[^)])%n",&channels,label,&read)==2);
    assert(channels==2 && !strcmp(label,"FL+FR") && read==18);
    unsigned hex=0;long long num=0;short octal=0;
    assert(av_sscanf("0xCAFE -145 010","%x %lld %hi",&hex,&num,&octal)==3);
    assert(hex==0xcafe && num==-145 && octal==8);
    assert(av_sscanf("","%d",&channels)==-1);
    assert(av_sscanf("no","%d",&channels)==0);
    assert(av_sscanf("skip 48000 Hz","%*s %d %2s",&channels,label)==2 && channels==48000 && !strcmp(label,"Hz"));
    const char *cases[]={"0.4999999850988388","0x1.3adfa3f0000070000cp12","0x1.00000000000008001p0","0x1p-1074","-0x1p-1075","0x1.8p-1074","0x1.ffffffp127","0x1p128","-0",NULL};
    for(int i=0;cases[i];i++){
        float f=0;double d=0;
        assert(av_sscanf(cases[i],"%f",&f)==1 && av_sscanf(cases[i],"%lf",&d)==1);
        printf("scan[%d] %a %a\n",i,(double)f,d);
    }
}
int main(void){scanning();av_log_set_level(AV_LOG_QUIET);expressions();dates();puts("eval ABI OK");return 0;}
