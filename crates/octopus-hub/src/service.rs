use crate::{Failure, run};
use std::{ffi::OsString, time::Duration};
use tokio::sync::watch;
use windows_service::{
    define_windows_service,
    service::{
        ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus,
        ServiceType,
    },
    service_control_handler::{self, ServiceControlHandlerResult, ServiceStatusHandle},
    service_dispatcher,
};

const NAME: &str = "WindowsAxon.Hub";
define_windows_service!(ffi_main, service_main);

pub(super) fn dispatch() -> Result<(), Failure> {
    service_dispatcher::start(NAME, ffi_main)?;
    Ok(())
}

fn service_main(_: Vec<OsString>) {
    if let Err(failure) = start() {
        eprintln!("Octopus Hub service: {failure}");
    }
}

fn start() -> Result<(), Failure> {
    let (stop, receiver) = watch::channel(false);
    let (send_status, status_handle) = std::sync::mpsc::sync_channel::<ServiceStatusHandle>(1);
    let status = service_control_handler::register(NAME, move |request| match request {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            if let Ok(status) = status_handle.try_recv() {
                let _ = update(
                    &status,
                    ServiceState::StopPending,
                    ServiceControlAccept::empty(),
                    0,
                    1,
                    5,
                );
            }
            let _ = stop.send(true);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    })?;
    send_status.send(status)?;
    update(
        &status,
        ServiceState::StartPending,
        ServiceControlAccept::empty(),
        0,
        1,
        15,
    )?;
    let result = (|| -> Result<(), Failure> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        runtime.block_on(run(receiver, || {
            update(
                &status,
                ServiceState::Running,
                ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
                0,
                0,
                0,
            )?;
            Ok(())
        }))
    })();
    update(
        &status,
        ServiceState::Stopped,
        ServiceControlAccept::empty(),
        if result.is_ok() { 0 } else { 1 },
        0,
        0,
    )?;
    result
}

fn update(
    status: &ServiceStatusHandle,
    current_state: ServiceState,
    controls_accepted: ServiceControlAccept,
    code: u32,
    checkpoint: u32,
    seconds: u64,
) -> windows_service::Result<()> {
    status.set_service_status(ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state,
        controls_accepted,
        exit_code: ServiceExitCode::Win32(code),
        checkpoint,
        wait_hint: Duration::from_secs(seconds),
        process_id: None,
    })
}
