//! A stand-in service, so `svcinit` has something real to start and stop.
//!
//! It does nothing but stay alive until it is signalled. The point of the
//! fixture is the wrapper, not the service.

fn main() {
    println!("service fixture ready");
    loop {
        std::thread::sleep(std::time::Duration::from_secs(60));
    }
}
