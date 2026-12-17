//! 平衡二叉树。节点不拥有上层元素，删除时把空闲节点交还调用方复用。
use crate::avutil::{av_free, av_mallocz};
use std::{ffi::c_void, ptr::null_mut};
type Ptr = *mut c_void;
type Link = *mut Node;
type Cmp = unsafe extern "C" fn(Ptr, Ptr) -> i32;
#[repr(C)]
struct Node {
    child: [Link; 2],
    elem: Ptr,
    height: i32,
}
#[unsafe(no_mangle)]
static av_tree_node_size: i32 = size_of::<Node>() as i32;
#[unsafe(no_mangle)]
extern "C" fn av_tree_node_alloc() -> Link {
    av_mallocz(size_of::<Node>()).cast()
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_tree_find(mut p: Link, key: Ptr, cmp: Option<Cmp>, next: *mut Ptr) -> Ptr {
    let Some(cmp) = cmp else { return null_mut() };
    // SAFETY: 遍历时调用者保持树不变，next 非空时可写两个元素地址。
    unsafe {
        while !p.is_null() {
            let v = cmp(key, (*p).elem);
            if v == 0 {
                if !next.is_null() {
                    for i in 0..2 {
                        let mut c = (*p).child[i];
                        if !c.is_null() {
                            while !(*c).child[1 - i].is_null() {
                                c = (*c).child[1 - i]
                            }
                            *next.add(i) = (*c).elem
                        }
                    }
                }
                return (*p).elem;
            }
            let dir = usize::from(v > 0);
            if !next.is_null() {
                *next.add(1 - dir) = (*p).elem
            }
            p = (*p).child[dir]
        }
    }
    null_mut()
}
unsafe fn height(p: Link) -> i32 {
    // SAFETY: 空子树高度为零，非空节点由上层的树持有。
    unsafe { p.as_ref().map_or(0, |n| n.height) }
}
unsafe fn refresh(p: Link) {
    // SAFETY: 平衡时当前节点非空，两棵子树的高度已更新。
    unsafe { (*p).height = 1 + height((*p).child[0]).max(height((*p).child[1])) }
}
unsafe fn rotate(p: Link, i: usize) -> Link {
    // SAFETY: 较高一侧必定有子节点。先断开再回接，避免产生环。
    unsafe {
        let q = (*p).child[i];
        (*p).child[i] = (*q).child[1 - i];
        (*q).child[1 - i] = p;
        refresh(p);
        refresh(q);
        q
    }
}
unsafe fn balance(p: Link) -> Link {
    // SAFETY: 修改路径由本次插入或删除操作独占。
    unsafe {
        refresh(p);
        let diff = height((*p).child[1]) - height((*p).child[0]);
        if diff.abs() < 2 {
            return p;
        }
        let i = usize::from(diff > 0);
        let q = (*p).child[i];
        if height((*q).child[1 - i]) > height((*q).child[i]) {
            (*p).child[i] = rotate(q, 1 - i)
        }
        rotate(p, i)
    }
}
unsafe fn edit(slot: *mut Link, key: Ptr, cmp: Cmp, spare: *mut Link) -> Ptr {
    // SAFETY: slot 指向树根或父节点的独占子指针，递归深度受平衡树高度约束。
    unsafe {
        let p = *slot;
        if p.is_null() {
            if (*spare).is_null() {
                return key;
            }
            let new = spare.replace(null_mut());
            new.write(Node {
                child: [null_mut(); 2],
                elem: key,
                height: 1,
            });
            *slot = new;
            return null_mut();
        }
        let v = cmp((*p).elem, key);
        let ret = if v == 0 {
            if !(*spare).is_null() {
                return (*p).elem;
            }
            let [l, r] = (*p).child;
            if l.is_null() || r.is_null() {
                *slot = if l.is_null() { r } else { l };
                *spare = p;
                (*p).child = [null_mut(); 2];
                return null_mut();
            }
            let mut prev = l;
            while !(*prev).child[1].is_null() {
                prev = (*prev).child[1]
            }
            (*p).elem = (*prev).elem;
            edit(&raw mut (*p).child[0], (*prev).elem, cmp, spare)
        } else {
            edit(&raw mut (*p).child[usize::from(v < 0)], key, cmp, spare)
        };
        *slot = balance(p);
        ret
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_tree_insert(
    root: *mut Link,
    key: Ptr,
    cmp: Option<Cmp>,
    spare: *mut Link,
) -> Ptr {
    if root.is_null() || spare.is_null() {
        return key;
    }
    let Some(cmp) = cmp else { return key };
    // SAFETY: 原接口要求调用者独占树和节点槽。
    unsafe { edit(root, key, cmp, spare) }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_tree_destroy(p: Link) {
    // SAFETY: 后序释放节点，不释放上层拥有的元素。
    unsafe {
        if !p.is_null() {
            for child in (*p).child {
                av_tree_destroy(child)
            }
            av_free(p.cast())
        }
    }
}
#[unsafe(no_mangle)]
unsafe extern "C" fn av_tree_enumerate(p: Link, arg: Ptr, cmp: Option<Cmp>, visit: Option<Cmp>) {
    if p.is_null() {
        return;
    }
    // SAFETY: 遍历回调不修改树结构，按比较结果截取左右子树。
    unsafe {
        let v = cmp.map_or(0, |f| f(arg, (*p).elem));
        if v >= 0 {
            av_tree_enumerate((*p).child[0], arg, cmp, visit)
        }
        if v == 0
            && let Some(f) = visit
        {
            f(arg, (*p).elem);
        }
        if v <= 0 {
            av_tree_enumerate((*p).child[1], arg, cmp, visit)
        }
    }
}
