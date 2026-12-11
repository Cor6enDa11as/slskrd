//! Admission is a transaction: either expiration wins before side effects,
//! or the caller waits for the accepted operation's real result (not a timeout).
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, MutexGuard,
};
use std::time::Instant;

#[derive(Default)]
pub(super) struct WorkerControl {
    pub(super) stopping: Arc<AtomicBool>,
    effects: Mutex<()>,
}
impl WorkerControl {
    pub(super) fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }
    pub(super) fn check(&self) -> Result<(), String> {
        if self.stopping.load(Ordering::Acquire) {
            Err("движок остановлен".into())
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Admission {
    Pending,
    Accepted,
    Expired,
}

/// Public only because Queued is a public transport type. Construct via Queued::new.
pub struct Request {
    pub(super) deadline: Instant,
    admission: Mutex<Admission>,
}
impl Request {
    pub(super) fn new(deadline: Instant) -> Arc<Self> {
        Arc::new(Self {
            deadline,
            admission: Mutex::new(Admission::Pending),
        })
    }
    pub(super) fn check(&self) -> Result<(), String> {
        let phase = self.admission.lock().unwrap_or_else(|p| p.into_inner());
        if *phase == Admission::Expired || Instant::now() >= self.deadline {
            Err("истёк срок команды до запуска следующего действия".into())
        } else {
            Ok(())
        }
    }
    fn accept(&self) -> Result<(), String> {
        let mut phase = self.admission.lock().unwrap_or_else(|p| p.into_inner());
        if *phase == Admission::Expired || Instant::now() >= self.deadline {
            if *phase == Admission::Pending {
                *phase = Admission::Expired;
            }
            return Err("истёк срок команды до запуска следующего действия".into());
        }
        *phase = Admission::Accepted;
        Ok(())
    }
    /// The same lock as accept: true guarantees there can be no side effects.
    pub(super) fn expire(&self) -> bool {
        let mut phase = self.admission.lock().unwrap_or_else(|p| p.into_inner());
        if *phase == Admission::Accepted {
            false
        } else {
            *phase = Admission::Expired;
            true
        }
    }
}

pub(super) struct Caller(pub(super) Arc<Request>);
impl Drop for Caller {
    fn drop(&mut self) {
        self.0.expire();
    }
}
impl Caller {
    pub(super) async fn wait<T>(
        &self,
        mut rx: tokio::sync::oneshot::Receiver<Result<T, String>>,
    ) -> Result<T, String> {
        match tokio::time::timeout_at(self.0.deadline.into(), &mut rx).await {
            Ok(result) => result.map_err(|_| "движок остановлен".to_owned())?,
            Err(_) if self.0.expire() => Err("истёк срок команды до принятия движком".into()),
            // Accepted before expiration: never report a false negative while
            // the worker may be committing a transfer. Await its actual result.
            Err(_) => rx.await.map_err(|_| {
                "движок остановлен после принятия команды; проверьте историю загрузок".to_owned()
            })?,
        }
    }
    pub(super) fn wait_sync<T>(
        &self,
        rx: std::sync::mpsc::Receiver<Result<T, String>>,
    ) -> Result<T, String> {
        match rx.recv_timeout(self.0.deadline.saturating_duration_since(Instant::now())) {
            Ok(result) => result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !self.0.expire() => {
                rx.recv().map_err(|_| {
                    "движок остановлен после принятия команды; проверьте историю загрузок"
                        .to_owned()
                })?
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                Err("истёк срок команды до принятия движком".into())
            }
            Err(_) => Err("движок остановлен".into()),
        }
    }
}

pub(super) struct Operation<'a> {
    pub(super) control: &'a WorkerControl,
    pub(super) request: Option<&'a Request>,
}
impl Operation<'_> {
    pub(super) fn check(&self) -> Result<(), String> {
        self.control.check()?;
        if let Some(request) = self.request {
            request.check()?;
        }
        Ok(())
    }
    /// Serializes starts and checks stop/expiration at their admission point.
    /// An operation already inside this critical section may finish its current
    /// action; shutdown waits for the actual worker exit before client cancel.
    pub(super) fn accept(&self) -> Result<MutexGuard<'_, ()>, String> {
        let guard = self
            .control
            .effects
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        self.control.check()?;
        if let Some(request) = self.request {
            request.accept()?;
        }
        Ok(guard)
    }
}
