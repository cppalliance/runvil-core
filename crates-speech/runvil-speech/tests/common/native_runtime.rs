// Worker startup and shutdown belong on dedicated blocking threads.

use std::time::Duration;

use crate::SpeechEndpoint;

pub(crate) fn start(config: crate::SpeechConfig) -> SpeechEndpoint {
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let startup = std::thread::spawn(move || {
        let service = SpeechEndpoint::new();
        let result = service
            .load_initial(|| Ok(Some(config)), None, &tokio_util::sync::CancellationToken::new())
            .map(|()| service);
        drop(result_tx.send(result));
    });
    let service = result_rx
        .recv_timeout(Duration::from_secs(180))
        .expect("native runtime startup completes within its bound")
        .expect("engine loads");
    startup.join().expect("runtime startup thread does not panic");
    service
}

pub(crate) fn shutdown(service: SpeechEndpoint) {
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    let shutdown = std::thread::spawn(move || {
        service.shutdown();
        let _ = finished_tx.send(());
    });
    finished_rx
        .recv_timeout(Duration::from_secs(30))
        .expect("native runtime shutdown completes within its bound");
    shutdown
        .join()
        .expect("runtime shutdown thread does not panic");
}
