//! JSON-Lines stdio RPC server for `orca-computerd`.

use std::sync::Arc;

use agent_computer::{
    DesktopAction, DesktopPlatformAdapter, IpcErrorBody, IpcRequest, IpcResponse, SessionConfig,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, stdin, stdout};

pub async fn serve_stdio(adapter: Arc<dyn DesktopPlatformAdapter>) -> Result<(), String> {
    let mut reader = BufReader::new(stdin());
    let mut writer = stdout();
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let request: IpcRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(err) => {
                write_response(
                    &mut writer,
                    IpcResponse {
                        id: "unknown".into(),
                        result: None,
                        error: Some(IpcErrorBody {
                            code: "parse_error".into(),
                            message: err.to_string(),
                        }),
                    },
                )
                .await?;
                continue;
            }
        };
        let response = dispatch(adapter.clone(), request).await;
        write_response(&mut writer, response).await?;
    }
    Ok(())
}

async fn write_response(
    writer: &mut tokio::io::Stdout,
    response: IpcResponse,
) -> Result<(), String> {
    let mut payload = serde_json::to_string(&response).map_err(|e| e.to_string())?;
    payload.push('\n');
    writer
        .write_all(payload.as_bytes())
        .await
        .map_err(|e| e.to_string())?;
    writer.flush().await.map_err(|e| e.to_string())?;
    Ok(())
}

async fn dispatch(adapter: Arc<dyn DesktopPlatformAdapter>, request: IpcRequest) -> IpcResponse {
    let result = match request.method.as_str() {
        "session.start" => match serde_json::from_value::<SessionConfig>(request.params.clone()) {
            Ok(config) => adapter
                .start_session(config)
                .await
                .map(|info| serde_json::to_value(info).unwrap_or(Value::Null)),
            Err(err) => Err(agent_computer::ComputerError::Invalid(err.to_string())),
        },
        "session.stop" => {
            let session_id = request
                .params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            adapter
                .stop_session(session_id)
                .await
                .map(|_| json!({ "ok": true }))
        }
        "session.indicator" => {
            let session_id = request
                .params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            adapter
                .indicator_visible(session_id)
                .await
                .map(|visible| json!({ "visible": visible }))
        }
        "emergency.stop" => adapter
            .emergency_stop()
            .await
            .map(|_| json!({ "stopped": true })),
        "observe.screen" => {
            let session_id = request
                .params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            adapter
                .observe(session_id)
                .await
                .map(|obs| serde_json::to_value(obs).unwrap_or(Value::Null))
        }
        "observe.apps" => {
            let session_id = request
                .params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            adapter
                .list_applications(session_id)
                .await
                .map(|apps| serde_json::to_value(apps).unwrap_or(Value::Null))
        }
        "action.execute" => {
            let session_id = request
                .params
                .get("session_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            match serde_json::from_value::<DesktopAction>(
                request
                    .params
                    .get("action")
                    .cloned()
                    .unwrap_or(Value::Null),
            ) {
                Ok(action) => adapter
                    .execute_action(&session_id, action)
                    .await
                    .map(|v| serde_json::to_value(v).unwrap_or(Value::Null)),
                Err(err) => Err(agent_computer::ComputerError::Invalid(err.to_string())),
            }
        }
        "capabilities" => Ok(serde_json::to_value(adapter.capabilities()).unwrap_or(Value::Null)),
        other => Err(agent_computer::ComputerError::Invalid(format!(
            "unknown method `{other}`"
        ))),
    };

    match result {
        Ok(value) => IpcResponse {
            id: request.id,
            result: Some(value),
            error: None,
        },
        Err(err) => IpcResponse {
            id: request.id,
            result: None,
            error: Some(IpcErrorBody {
                code: "computer_error".into(),
                message: err.to_string(),
            }),
        },
    }
}
