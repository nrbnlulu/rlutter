//! wgpu runs completed map and submitted-work callbacks synchronously inside
//! `Queue::submit`, `Device::poll` and `Surface::configure`. A callback that
//! uses the shared queue must therefore not take the engine mutex again.

#![cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]

use std::{
    ffi::c_void,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    time::Duration,
};

use flutter_gpu_queue::{QueueLockHooks, SharedQueue};

/// Stands in for Impeller's non-recursive queue mutex. A second `lock` while
/// held would deadlock the real one; this records it instead of hanging.
#[derive(Default)]
struct EngineMutex {
    mutex: parking_lot::Mutex<()>,
    owner: parking_lot::Mutex<Option<std::thread::ThreadId>>,
    relocked: AtomicBool,
    locks: AtomicUsize,
    unlocks: AtomicUsize,
}

unsafe extern "C" fn lock(user_data: *mut c_void) {
    let engine = unsafe { &*user_data.cast::<EngineMutex>() };
    let me = std::thread::current().id();
    if *engine.owner.lock() == Some(me) {
        engine.relocked.store(true, Ordering::SeqCst);
    } else {
        std::mem::forget(engine.mutex.lock());
        *engine.owner.lock() = Some(me);
    }
    engine.locks.fetch_add(1, Ordering::SeqCst);
}

unsafe extern "C" fn unlock(user_data: *mut c_void) {
    let engine = unsafe { &*user_data.cast::<EngineMutex>() };
    engine.unlocks.fetch_add(1, Ordering::SeqCst);
    if !engine.relocked.load(Ordering::SeqCst) {
        *engine.owner.lock() = None;
        // SAFETY: locked by this thread in `lock`, whose guard was forgotten.
        unsafe { engine.mutex.force_unlock() };
    }
}

fn queue_with_engine_mutex() -> (wgpu::Device, Arc<SharedQueue>, Arc<EngineMutex>) {
    let (device, queue) = wgpu::Device::noop(&Default::default());
    let queue = Arc::new(SharedQueue::new(queue));
    let engine = Arc::new(EngineMutex::default());
    // SAFETY: `engine` outlives every use of the queue in these tests.
    unsafe {
        queue.install_lock_hooks(QueueLockHooks {
            user_data: Arc::as_ptr(&engine).cast_mut().cast(),
            lock,
            unlock,
        });
    }
    (device, queue, engine)
}

/// Registers a mapping callback that submits through the shared queue, like a
/// plugin chaining work off a readback.
fn submit_when_mapped(device: &wgpu::Device, queue: &Arc<SharedQueue>) -> Arc<AtomicBool> {
    let buffer = device.create_buffer(&wgpu::BufferDescriptor {
        label: None,
        size: 4,
        usage: wgpu::BufferUsages::MAP_READ | wgpu::BufferUsages::COPY_DST,
        mapped_at_creation: false,
    });
    let ran = Arc::new(AtomicBool::new(false));
    let (queue, done, keep) = (Arc::clone(queue), Arc::clone(&ran), buffer.clone());
    buffer.map_async(wgpu::MapMode::Read, .., move |result| {
        result.unwrap();
        drop(keep);
        queue.submit([]);
        done.store(true, Ordering::SeqCst);
    });
    ran
}

#[test]
fn a_callback_fired_inside_submit_can_submit() {
    let (device, queue, engine) = queue_with_engine_mutex();
    let ran = submit_when_mapped(&device, &queue);

    queue.submit([]);

    assert!(
        ran.load(Ordering::SeqCst),
        "callback did not fire in submit"
    );
    assert!(
        !engine.relocked.load(Ordering::SeqCst),
        "engine mutex relocked"
    );
}

/// The shape of `Surface::configure`: the shell holds the guard around a wgpu
/// call that waits for the GPU and then fires callbacks.
#[test]
fn a_callback_fired_while_a_guard_is_held_can_submit() {
    let (device, queue, engine) = queue_with_engine_mutex();
    let ran = submit_when_mapped(&device, &queue);

    let guard = queue.lock();
    device.poll(wgpu::PollType::wait_indefinitely()).unwrap();
    drop(guard);

    assert!(ran.load(Ordering::SeqCst), "callback did not fire in poll");
    assert!(
        !engine.relocked.load(Ordering::SeqCst),
        "engine mutex relocked"
    );
}

#[test]
fn other_threads_wait_until_the_outermost_guard_drops() {
    let (_device, queue, engine) = queue_with_engine_mutex();
    let outer = queue.lock();
    let inner = queue.lock();
    let (sender, receiver) = mpsc::channel();
    let other = {
        let queue = Arc::clone(&queue);
        std::thread::spawn(move || {
            queue.submit([]);
            sender.send(()).unwrap();
        })
    };

    // Release order must not matter: the mutex follows the last guard.
    drop(outer);
    assert!(receiver.recv_timeout(Duration::from_millis(200)).is_err());
    drop(inner);
    receiver.recv_timeout(Duration::from_secs(5)).unwrap();
    other.join().unwrap();

    assert!(
        !engine.relocked.load(Ordering::SeqCst),
        "engine mutex relocked"
    );
    assert_eq!(
        engine.locks.load(Ordering::SeqCst),
        engine.unlocks.load(Ordering::SeqCst)
    );
}
