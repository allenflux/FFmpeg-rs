//! 回调执行器。优先级链表由任务内置的 next 指针串联，不为等待中的任务复制媒体数据。
//! 对线程数的请求同时服从 CPU 配额和本机可用并行度。
use super::*;
use crate::{avutil::av_mallocz, limits::av_cpu_count};
use std::{
    sync::{
        Arc,
        atomic::{AtomicI32, Ordering},
    },
    thread::{self, JoinHandle},
};
#[repr(C)]
#[derive(Clone, Copy)]
struct Callbacks {
    user: Ptr,
    local: i32,
    higher: Option<unsafe extern "C" fn(Ptr, Ptr) -> i32>,
    ready: Option<unsafe extern "C" fn(Ptr, Ptr) -> i32>,
    run: Option<unsafe extern "C" fn(Ptr, Ptr, Ptr) -> i32>,
}
struct Pending {
    first: Ptr,
    stop: bool,
    executing: bool,
}
struct Shared {
    cb: Callbacks,
    locals: *mut u8,
    list: Mutex<Pending>,
    wake: Condvar,
}
// SAFETY: 回调上下文支持并发使用，链表由同一锁串行操作。
unsafe impl Send for Shared {}
// SAFETY: 每个工作线程只使用自己独立的局部存储，调度状态在锁内访问。
unsafe impl Sync for Shared {}
impl Drop for Shared {
    fn drop(&mut self) {
        // SAFETY: 线程结束且所有共享持有者已退出，局部存储不再被引用。
        unsafe { av_free(self.locals.cast()) }
    }
}
impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, Pending> {
        self.list.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn work(&self, id: usize, wait: bool) {
        let (Some(ready), Some(run)) = (self.cb.ready, self.cb.run) else {
            return;
        };
        let mut pending = self.lock();
        loop {
            if pending.stop {
                return;
            }
            let mut link = &raw mut pending.first;
            // SAFETY: AVTask 首字段为 next。任务在出队前由调用者保持有效，出队后才无锁运行。
            unsafe {
                while !(*link).is_null() && ready(*link, self.cb.user) == 0 {
                    link = (*link).cast::<Ptr>()
                }
                if !(*link).is_null() {
                    let task = *link;
                    *link = task.cast::<Ptr>().replace(null_mut());
                    drop(pending);
                    run(
                        task,
                        self.locals.add(id * self.cb.local as usize).cast(),
                        self.cb.user,
                    );
                    pending = self.lock();
                    continue;
                }
            }
            if !wait {
                pending.executing = false;
                return;
            }
            pending = self.wake.wait(pending).unwrap_or_else(|e| e.into_inner());
        }
    }
}
struct Executor {
    data: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
}
impl Drop for Executor {
    fn drop(&mut self) {
        self.data.lock().stop = true;
        self.data.wake.notify_all();
        for worker in self.workers.drain(..) {
            if worker.thread().id() != thread::current().id() {
                let _ = worker.join();
            }
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_executor_alloc(cb: *const Callbacks, count: i32) -> *mut Executor {
    // SAFETY: 复制公开回调表，回调本身和 user_data 在释放执行器前有效。
    let Some(&cb) = (unsafe { cb.as_ref() }) else {
        return null_mut();
    };
    if cb.local < 0
        || count < 0
        || cb.user.is_null()
        || cb.higher.is_none()
        || cb.ready.is_none()
        || cb.run.is_none()
    {
        return null_mut();
    }
    let n = count.min(av_cpu_count()) as usize;
    let Some(size) = n.max(1).checked_mul(cb.local as usize) else {
        return null_mut();
    };
    let locals = av_mallocz(size).cast::<u8>();
    if locals.is_null() {
        return null_mut();
    }
    let data = Arc::new(Shared {
        cb,
        locals,
        list: Mutex::new(Pending {
            first: null_mut(),
            stop: false,
            executing: false,
        }),
        wake: Condvar::new(),
    });
    let mut e = Executor {
        data,
        workers: Vec::new(),
    };
    if e.workers.try_reserve(n).is_err() {
        return null_mut();
    }
    for i in 0..n {
        let d = e.data.clone();
        let Ok(worker) = thread::Builder::new().spawn(move || d.work(i, true)) else {
            return null_mut();
        };
        e.workers.push(worker)
    }
    own(e)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_executor_execute(p: *const Executor, t: Ptr) {
    // SAFETY: 持有执行器期间允许并发提交，不与执行器销毁并行。
    let Some(e) = (unsafe { p.as_ref() }) else {
        return;
    };
    let d = &e.data;
    let mut pending = d.lock();
    if !t.is_null()
        && let Some(higher) = d.cb.higher
    {
        let mut link = &raw mut pending.first;
        // SAFETY: 调用者提供未入队的 AVTask，首字段为可写入的链表指针。
        unsafe {
            while !(*link).is_null() && higher(*link, t) != 0 {
                link = (*link).cast::<Ptr>()
            }
            *t.cast::<Ptr>() = *link;
            *link = t
        }
    }
    if !e.workers.is_empty() {
        d.wake.notify_one();
        return;
    }
    if pending.executing {
        return;
    }
    pending.executing = true;
    drop(pending);
    d.work(0, false)
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_executor_free(p: *mut *mut Executor) {
    // SAFETY: 停止接单后唤醒并等待所有后台工作线程。
    unsafe { release(p) }
}

type Worker = unsafe extern "C" fn(Ptr, i32, i32, i32, i32) -> i32;
type WorkerOld = unsafe extern "C" fn(Ptr, i32, i32, i32, i32);
type Main = unsafe extern "C" fn(Ptr) -> i32;
type MainOld = unsafe extern "C" fn(Ptr);
enum Jobs {
    Current(Worker, Option<Main>),
    Old(WorkerOld, Option<MainOld>),
}
struct Slice {
    arg: Ptr,
    jobs: Jobs,
    n: i32,
}
// SAFETY: 接口要求上层回调可并行访问 arg，每个分片只分派给一个工作线程。
unsafe impl Sync for Slice {}
impl Slice {
    fn run(&self, id: i32, active: i32, total: i32, next: &AtomicI32, error: &AtomicI32) {
        let mut job = id;
        while job < total && error.load(Ordering::Acquire) == 0 {
            // SAFETY: 回调在 execute 整个同步调用内有效，所有下标均在有效范围。
            let rc = unsafe {
                match self.jobs {
                    Jobs::Current(f, _) => f(self.arg, job, id, total, active),
                    Jobs::Old(f, _) => {
                        f(self.arg, job, id, total, active);
                        0
                    }
                }
            };
            if rc != 0 {
                let _ = error.compare_exchange(0, rc, Ordering::AcqRel, Ordering::Relaxed);
                break;
            }
            job = next
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |x| {
                    (x < total).then(|| x + 1)
                })
                .unwrap_or(total)
        }
    }
    fn main(&self) -> i32 {
        // SAFETY: 主回调仅在请求时由提交线程调用一次。
        unsafe {
            match self.jobs {
                Jobs::Current(_, Some(f)) => f(self.arg),
                Jobs::Old(_, Some(f)) => {
                    f(self.arg);
                    0
                }
                _ => 0,
            }
        }
    }
}
unsafe fn make(out: *mut *mut Slice, arg: Ptr, jobs: Jobs, n: i32) -> i32 {
    if out.is_null() || n < 0 {
        return -22;
    }
    let cap = av_cpu_count().max(1);
    let n = if n == 0 { cap.min(16) } else { n.min(cap) };
    let p = own(Slice { arg, jobs, n });
    // SAFETY: 输出槽由调用者提供。
    unsafe { *out = p }
    if p.is_null() { -12 } else { n }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_slicethread_create2(
    out: *mut *mut Slice,
    arg: Ptr,
    worker: Option<Worker>,
    main: Option<Main>,
    n: i32,
) -> i32 {
    let Some(w) = worker else { return -22 };
    // SAFETY: 当前版本使用带返回码的回调。
    unsafe { make(out, arg, Jobs::Current(w, main), n) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_slicethread_create(
    out: *mut *mut Slice,
    arg: Ptr,
    worker: Option<WorkerOld>,
    main: Option<MainOld>,
    n: i32,
) -> i32 {
    let Some(w) = worker else { return -22 };
    // SAFETY: 旧版回调无返回值，避免跨签名转换。
    unsafe { make(out, arg, Jobs::Old(w, main), n) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_slicethread_execute2(p: *const Slice, n: i32, main: i32) -> i32 {
    // SAFETY: 上层保证调用返回前不销毁分片上下文。
    let Some(s) = (unsafe { p.as_ref() }) else {
        return -22;
    };
    if n <= 0 {
        return -22;
    }
    let use_main = main != 0 && matches!(s.jobs, Jobs::Current(_, Some(_)) | Jobs::Old(_, Some(_)));
    let active = n.min(s.n);
    let next = &AtomicI32::new(active);
    let error = &AtomicI32::new(0);
    let rc = thread::scope(|scope| {
        for id in i32::from(!use_main)..active {
            if thread::Builder::new()
                .spawn_scoped(scope, move || s.run(id, active, n, next, error))
                .is_err()
            {
                error.store(-12, Ordering::Release);
                return -12;
            }
        }
        if use_main {
            s.main()
        } else {
            s.run(0, active, n, next, error);
            0
        }
    });
    if rc != 0 {
        rc
    } else {
        error.load(Ordering::Acquire)
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_slicethread_execute(p: *const Slice, n: i32, main: i32) {
    // SAFETY: 旧版接口忽略分片回调的错误码。
    unsafe {
        avpriv_slicethread_execute2(p, n, main);
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn avpriv_slicethread_free(p: *mut *mut Slice) {
    // SAFETY: 同步任务完成后才能释放上下文。
    unsafe { release(p) }
}
