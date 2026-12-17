/* 9.1.git AVTX。原实现可能将输入作为工作区，所有用例都独立分配并留足尾部空间。 */
#include <assert.h>
#include <math.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <libavutil/tx.h>
static void run(enum AVTXType type,int inverse,int length,double scale,
                int flags,double *input,double *output,int stride){
    AVTXContext *ctx=NULL;av_tx_fn fn=NULL;
    assert(!av_tx_init(&ctx,&fn,type,inverse,length,&scale,flags|AV_TX_UNALIGNED));
    assert(ctx && fn);
    fn(ctx,output,input,stride*sizeof(double));
    av_tx_uninit(&ctx);assert(!ctx);av_tx_uninit(&ctx);
}
static void close_to(double value,double expected){
    assert(isfinite(value) && fabs(value-expected)<=1e-8*(1+fabs(expected)));
}
static void fft(void){
    _Alignas(64) double input[128]={0},spectrum[128]={0},output[128]={0};
    for(int i=0;i<32;i++)input[i]=i+1;
    run(AV_TX_DOUBLE_FFT,0,16,1,0,input,spectrum,2);
    close_to(spectrum[0],256);close_to(spectrum[1],272);
    run(AV_TX_DOUBLE_FFT,1,16,1,AV_TX_INPLACE,spectrum,spectrum,2);
    for(int i=0;i<32;i++)close_to(spectrum[i],(i+1)*16);
    for(int i=0;i<16;i++)input[i]=i+1;
    run(AV_TX_DOUBLE_RDFT,0,16,1,0,input,spectrum,1);
    close_to(spectrum[0],136);close_to(spectrum[1],0);
    run(AV_TX_DOUBLE_RDFT,1,16,1./16,0,spectrum,output,2);
    for(int i=0;i<16;i++)close_to(output[i],i+1);
    AVTXContext *ctx=NULL;av_tx_fn fn=NULL;
    _Alignas(64) AVComplexFloat source[16]={{1,0}},result[16]={0};
    assert(!av_tx_init(&ctx,&fn,AV_TX_FLOAT_FFT,0,16,NULL,AV_TX_UNALIGNED));
    fn(ctx,result,source,sizeof(*source));av_tx_uninit(&ctx);
    for(int i=0;i<16;i++){close_to(result[i].re,1);close_to(result[i].im,0);}
    _Alignas(64) AVComplexInt32 in[16]={{123456,0}},out[16]={0};
    assert(!av_tx_init(&ctx,&fn,AV_TX_INT32_FFT,0,16,NULL,AV_TX_UNALIGNED));
    fn(ctx,out,in,sizeof(*in));av_tx_uninit(&ctx);
    for(int i=0;i<16;i++){assert(out[i].re==123456 && out[i].im==0);}
}
static void mdct(void){
    _Alignas(64) double input[128]={0},output[128]={0};
    const int n=16;const double pi=acos(-1.);
    for(int i=0;i<2*n;i++)input[i]=i+1;
    run(AV_TX_DOUBLE_MDCT,0,n,.5,0,input,output,1);
    for(int k=0;k<n;k++){
        double expected=0;
        for(int i=0;i<2*n;i++)expected+=(i+1)*cos(pi/n*(i+.5+n*.5)*(k+.5));
        close_to(output[k],expected*.5);
    }
    for(int full=0;full<=1;full++){
        for(int i=0;i<n;i++)input[i]=i+1;
        run(AV_TX_DOUBLE_MDCT,1,n,1,full?AV_TX_FULL_IMDCT:0,input,output,1);
        for(int i=0;i<(full?2*n:n);i++){
            double expected=0;
            for(int k=0;k<n;k++)expected-=(k+1)*cos(pi/n*(i+.5+(full?n*.5:n))*(k+.5));
            close_to(output[i],expected);
        }
    }
}
static void dct(void){
    _Alignas(64) double input[128]={0},output[128]={0};
    const int n=8;const double pi=acos(-1.);
    const enum AVTXType types[]={AV_TX_DOUBLE_DCT,AV_TX_DOUBLE_DCT_I,AV_TX_DOUBLE_DST_I};
    for(int t=0;t<3;t++)for(int inv=0;inv<2;inv++){
        for(int i=0;i<n;i++)input[i]=i+1;
        /* 反向 DCT 系列按原实现使用两倍 len 的输入和输出。
         * DCT-I 和 DST-I 的逆变换隐含 0.5 系数，使用 scale=2 进行单位增益对照。 */
        run(types[t],inv,inv?n/2:n,(inv&&t!=0)?2.:1.,0,input,output,1);
        for(int k=0;k<n;k++){
            double sum=0;
            for(int i=0;i<n;i++){
                if(t==0)sum+=(i+1)*(inv?(i==0?1:2*cos(pi/n*(k+.5)*i)):2*cos(pi/n*(i+.5)*k));
                if(t==1)sum+=(i+1)*(i==0 || i==n-1?1:2)*cos(pi/(n-1)*i*k);
                if(t==2)sum+=2*(i+1)*sin(pi/(n+1)*(i+1)*(k+1));
            }
            close_to(output[k],sum);
        }
    }
}
int main(void){
    AVTXContext *ctx=NULL;av_tx_fn fn=NULL;
    assert(av_tx_init(&ctx,&fn,AV_TX_DOUBLE_MDCT,0,3,NULL,0)<0);
    assert(av_tx_init(&ctx,&fn,AV_TX_NB,0,4,NULL,0)<0);
    assert(av_tx_init(&ctx,&fn,AV_TX_DOUBLE_FFT,0,0,NULL,0)<0);
    fft();mdct();dct();
    puts("FFT, RDFT, MDCT, DCT, DST ABI OK");return 0;
}
