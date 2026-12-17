#include <libavutil/buffer.h>
#include <libavutil/container_fifo.h>
#include <libavutil/error.h>
#include <libavutil/fifo.h>
#include <libavutil/frame.h>
#include <libavutil/mem.h>
#include <libavutil/refstruct.h>
#include <libavutil/threadmessage.h>
#include <libavcodec/packet.h>
#include <assert.h>
#include <pthread.h>
#include <stdio.h>

static int fill(void *opaque, void *buf, size_t *n) {
    if(*(int*)opaque == 9) return -5;
    assert(*n);
    *n=1;
    *(int*)buf=(*(int*)opaque)++;
    return 0;
}
static int released,closed,reset,initialized;
static void cleanup(void *p) {released+=*(int*)p;}
static void *send_many(void *p){
    for(int i=0;i<4096;i++) assert(av_thread_message_queue_send(p,&i,0)==0);
    av_thread_message_queue_set_err_recv(p,-123);
    return NULL;
}
static void *blocked(void *p){
    int v=21;
    assert(av_thread_message_queue_send(p,&v,0)==-321);
    return NULL;
}
static void pool_done(void *arg){assert(arg==&closed);++closed;}
static void ref_done(AVRefStructOpaque arg){pool_done(arg.nc);}
static int init(AVRefStructOpaque arg,void *obj){assert(arg.nc==&closed);++initialized;*(int*)obj=19;return 0;}
static void on_reset(AVRefStructOpaque arg,void *obj){assert(arg.nc==&closed);++reset;*(int*)obj=13;}
static void on_free(AVRefStructOpaque arg,void *obj){assert(arg.nc==&closed);assert(*(int*)obj==13);++released;}
static void data_free(void *arg,uint8_t *p){assert(arg==&closed);++released;av_free(p);}
static AVBufferRef *make_buffer(void *arg,size_t size){
    ++initialized;
    return av_buffer_create(av_malloc(size),size,data_free,arg,0);
}
int main(void){
    AVFifo *f=av_fifo_alloc2(4,sizeof(int),AV_FIFO_FLAG_AUTO_GROW);assert(f);
    av_fifo_auto_grow_limit(f,8);
    int data[]={1,2,3,4,5,6,7,8,9},out[12]={0};
    assert(av_fifo_elem_size(f)==sizeof(int)&&av_fifo_write(f,data,4)==0);
    assert(!av_fifo_read(f,out,2)&&!av_fifo_write(f,data+4,2));
    assert(!av_fifo_grow2(f,1)&&!av_fifo_peek(f,out,3,1)&&out[2]==6);
    int value=7;size_t count=3;
    assert(av_fifo_write_from_cb(f,fill,&value,&count)==-5 && count==2);
    assert(av_fifo_can_read(f)==6&&av_fifo_can_write(f)==2);
    assert(av_fifo_write(f,data,3)==AVERROR(ENOSPC));
    assert(!av_fifo_read(f,out,6));
    for(int i=0;i<6;i++) assert(out[i]==3+i);
    assert(av_fifo_peek(f,out,0,SIZE_MAX)<0);
    av_fifo_reset2(f);av_fifo_freep2(&f);assert(!f);

    AVThreadMessageQueue *q=NULL;assert(!av_thread_message_queue_alloc(&q,3,sizeof(int)));
    assert(av_thread_message_queue_recv(q,out,AV_THREAD_MESSAGE_NONBLOCK)==AVERROR(EAGAIN));
    pthread_t producer;
    assert(!pthread_create(&producer,NULL,send_many,q));
    for(int i=0;i<4096;i++) assert(!av_thread_message_queue_recv(q,out,0)&&*out==i);
    assert(av_thread_message_queue_recv(q,out,0)==-123);
    assert(!pthread_join(producer,NULL));
    av_thread_message_queue_set_free_func(q,cleanup);
    for(int i=0;i<3;i++) assert(!av_thread_message_queue_send(q,data+i,0));
    assert(av_thread_message_queue_nb_elems(q)==3);
    assert(av_thread_message_queue_send(q,data,AV_THREAD_MESSAGE_NONBLOCK)==AVERROR(EAGAIN));
    assert(!pthread_create(&producer,NULL,blocked,q));
    av_thread_message_queue_set_err_send(q,-321);
    assert(!pthread_join(producer,NULL));
    av_thread_message_flush(q);assert(released==6);
    av_thread_message_queue_free(&q);assert(!q);

    AVContainerFifo *cq=av_container_fifo_alloc_avpacket(0);
    AVPacket *p=av_packet_alloc(),*r=av_packet_alloc(),*peek=NULL;
    assert(p&&r&&cq&&!av_new_packet(p,6));p->pts=63;
    assert(!av_container_fifo_write(cq,p,AV_CONTAINER_FIFO_FLAG_REF)&&p->size==6);
    assert(!av_container_fifo_write(cq,p,0)&&!p->size&&av_container_fifo_can_read(cq)==2);
    assert(!av_container_fifo_peek(cq,(void**)&peek,1)&&peek&&peek->pts==63);
    assert(!av_container_fifo_read(cq,r,0)&&r->size==6&&r->pts==63);
    av_container_fifo_drain(cq,1);assert(!av_container_fifo_can_read(cq));
    av_container_fifo_free(&cq);av_packet_free(&p);av_packet_free(&r);
    cq=av_container_fifo_alloc_avframe(0);
    AVFrame *frame=av_frame_alloc();frame->pts=42;
    assert(!av_container_fifo_write(cq,frame,0)&&frame->pts==AV_NOPTS_VALUE);
    assert(!av_container_fifo_read(cq,frame,0)&&frame->pts==42);
    av_frame_free(&frame);av_container_fifo_free(&cq);

    AVRefStructPool *pool=av_refstruct_pool_alloc_ext(sizeof(int),0,&closed,init,on_reset,on_free,ref_done);
    int *a=av_refstruct_pool_get(pool), *b=av_refstruct_ref(a);
    assert(*a==19&&!av_refstruct_exclusive(a));
    av_refstruct_unref(&a);assert(!a&&av_refstruct_exclusive(b));
    av_refstruct_replace(&a,b);av_refstruct_unref(&b);av_refstruct_unref(&a);
    a=av_refstruct_pool_get(pool);assert(*a==13&&initialized==1);
    av_refstruct_pool_uninit(&pool);assert(!pool&&!closed);
    av_refstruct_unref(&a);assert(closed==1&&released==7&&reset==2);
    AVBufferPool *bp=av_buffer_pool_init2(16,&closed,make_buffer,pool_done);
    AVBufferRef *x=av_buffer_pool_get(bp);assert(x&&av_buffer_pool_buffer_get_opaque(x)==&closed);
    uint8_t *saved=x->data;av_buffer_unref(&x);x=av_buffer_pool_get(bp);
    assert(x&&x->data==saved&&initialized==2);
    AVBufferRef *y=av_buffer_ref(x);av_buffer_pool_uninit(&bp);
    av_buffer_unref(&x);assert(!bp&&closed==1);
    av_buffer_unref(&y);assert(closed==2&&released==8);
    printf("queue 4096 init %d reset %d released %d closed %d\n",initialized,reset,released,closed);
    return 0;
}
