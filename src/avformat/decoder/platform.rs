// SPDX-License-Identifier: LGPL-2.1-or-later
//! 9.1.git 在未启用 JNI、MediaCodec、D3D11VA、QSV 时仍公开下列入口。
//! 对照 jni.c、mediacodec.c、d3d11va.c、qsv_api.c 的未编译后端分支，
//! 保留调用者探测平台能力时依赖的空值或 ENOSYS，不接管任何外部对象或声称已启用硬件。
use super::*;
#[unsafe(no_mangle)]
extern "C" fn av_jni_set_java_vm(_vm: *mut c_void, _log: *mut c_void) -> i32 {
    ENOSYS
}
#[unsafe(no_mangle)]
extern "C" fn av_jni_get_java_vm(_log: *mut c_void) -> *mut c_void {
    null_mut()
}
#[unsafe(no_mangle)]
extern "C" fn av_mediacodec_alloc_context() -> *mut c_void {
    null_mut()
}
#[unsafe(no_mangle)]
extern "C" fn av_mediacodec_default_init(
    _avctx: *mut CodecContext,
    _ctx: *mut c_void,
    _surface: *mut c_void,
) -> i32 {
    ENOSYS
}
#[unsafe(no_mangle)]
extern "C" fn av_mediacodec_default_free(_avctx: *mut CodecContext) {
    // 分配函数始终返回空指针，因此无平台资源需要销毁。
}
#[unsafe(no_mangle)]
extern "C" fn av_mediacodec_release_buffer(_buffer: *mut c_void, _render: i32) -> i32 {
    ENOSYS
}
#[unsafe(no_mangle)]
extern "C" fn av_mediacodec_render_buffer_at_time(_buffer: *mut c_void, _time: i64) -> i32 {
    ENOSYS
}
#[unsafe(no_mangle)]
extern "C" fn av_d3d11va_alloc_context() -> *mut c_void {
    null_mut()
}
#[unsafe(no_mangle)]
extern "C" fn av_qsv_alloc_context() -> *mut c_void {
    null_mut()
}
