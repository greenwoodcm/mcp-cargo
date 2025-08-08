use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};

#[derive(Serialize, Deserialize)]
struct McpRequest {
    jsonrpc: String,
    id: Option<Value>,
    method: String,
    params: Option<Value>,
}

#[derive(Serialize, Deserialize)]
struct McpResponse {
    jsonrpc: String,
    id: Option<Value>,
    result: Option<Value>,
    error: Option<Value>,
}

#[derive(Deserialize)]
struct CargoArgs {
    directory: Option<String>,
    command: String,
    args: Option<Vec<String>>,
    output_type: Option<String>,
}

fn save_output_to_temp(
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
) -> Result<String, String> {
    let timestamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();

    let temp_dir = PathBuf::from("/tmp").join(format!("mcp-cargo-{}", timestamp));
    fs::create_dir_all(&temp_dir).map_err(|e| format!("Failed to create temp dir: {}", e))?;

    fs::write(temp_dir.join("stdout"), stdout)
        .map_err(|e| format!("Failed to write stdout: {}", e))?;
    fs::write(temp_dir.join("stderr"), stderr)
        .map_err(|e| format!("Failed to write stderr: {}", e))?;
    fs::write(
        temp_dir.join("exit_code"),
        exit_code.map_or("None".to_string(), |c| c.to_string()),
    )
    .map_err(|e| format!("Failed to write exit_code: {}", e))?;

    Ok(temp_dir.to_string_lossy().to_string())
}

fn parse_test_output(output: &str) -> Value {
    let mut failed_tests = Vec::new();
    let lines: Vec<&str> = output.lines().collect();

    let failure_re = Regex::new(r"---- (.+?) stdout ----").unwrap();

    let mut current_failure = None;
    let mut in_failure_section = false;
    let mut failure_message = String::new();

    for line in lines {
        if let Some(caps) = failure_re.captures(line) {
            if let Some(prev_failure) = current_failure.take() {
                failed_tests.push(json!({
                    "test": prev_failure,
                    "message": failure_message.trim()
                }));
            }
            current_failure = Some(caps[1].to_string());
            failure_message.clear();
            in_failure_section = true;
        } else if in_failure_section && line.starts_with("----") && line.contains("stderr") {
            in_failure_section = false;
        } else if in_failure_section {
            failure_message.push_str(line);
            failure_message.push('\n');
        }
    }

    if let Some(failure) = current_failure {
        failed_tests.push(json!({
            "test": failure,
            "message": failure_message.trim()
        }));
    }

    json!({ "failed_tests": failed_tests })
}

fn parse_build_output(output: &str) -> Value {
    let lines: Vec<&str> = output.lines().collect();
    let mut errors = Vec::new();
    let mut warnings = Vec::new();

    let error_re = Regex::new(r"error(?:\[E\d+\])?: (.+)").unwrap();
    let warning_re = Regex::new(r"warning: (.+)").unwrap();

    for line in lines {
        if let Some(caps) = error_re.captures(line) {
            errors.push(caps[1].to_string());
        } else if let Some(caps) = warning_re.captures(line) {
            warnings.push(caps[1].to_string());
        }
    }

    json!({
        "errors": errors,
        "warnings": warnings
    })
}

fn execute_cargo(args: CargoArgs) -> Result<Value, String> {
    let mut cmd = Command::new("cargo");

    if let Some(dir) = &args.directory {
        cmd.current_dir(dir);
    }

    cmd.arg(&args.command);

    if let Some(cargo_args) = &args.args {
        cmd.args(cargo_args);
    }

    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

    let output = cmd
        .output()
        .map_err(|e| format!("Failed to execute cargo: {}", e))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let combined_output = format!("{}\n{}", stdout, stderr);

    let output_dir = save_output_to_temp(&stdout, &stderr, output.status.code())?;

    let mut result = match args.output_type.as_deref() {
        Some("test_failures") if args.command == "test" => parse_test_output(&combined_output),
        Some("build_errors") if args.command == "build" || args.command == "check" => {
            parse_build_output(&combined_output)
        }
        _ => json!({}),
    };

    if let Some(obj) = result.as_object_mut() {
        obj.insert("output_dir".to_string(), json!(output_dir));
    }

    Ok(result)
}

fn handle_request(request: McpRequest) -> McpResponse {
    match request.method.as_str() {
        "initialize" => McpResponse {
            jsonrpc: "2.0".to_string(),
            id: request.id,
            result: Some(json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "mcp-cargo",
                    "version": "0.1.0"
                }
            })),
            error: None,
        },
        "tools/list" => McpResponse {
            jsonrpc: "2.0".to_string(),
            id: request.id,
            result: Some(json!({
                "tools": [{
                    "name": "cargo",
                    "description": "Execute cargo commands with structured output options",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "directory": {
                                "type": "string",
                                "description": "Directory to run cargo in (optional)"
                            },
                            "command": {
                                "type": "string",
                                "description": "Cargo command (build, test, check, etc.)"
                            },
                            "args": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Arguments to pass to cargo command (optional)"
                            },
                            "output_type": {
                                "type": "string",
                                "enum": ["test_failures", "build_errors"],
                                "description": "Type of structured output (optional)"
                            }
                        },
                        "required": ["command"]
                    }
                }]
            })),
            error: None,
        },
        "tools/call" => {
            if let Some(params) = request.params {
                if let Some(name) = params.get("name") {
                    if name == "cargo" {
                        if let Some(arguments) = params.get("arguments") {
                            match serde_json::from_value::<CargoArgs>(arguments.clone()) {
                                Ok(args) => match execute_cargo(args) {
                                    Ok(result) => McpResponse {
                                        jsonrpc: "2.0".to_string(),
                                        id: request.id,
                                        result: Some(json!({
                                            "content": [{
                                                "type": "text",
                                                "text": serde_json::to_string_pretty(&result).unwrap()
                                            }]
                                        })),
                                        error: None,
                                    },
                                    Err(e) => McpResponse {
                                        jsonrpc: "2.0".to_string(),
                                        id: request.id,
                                        result: None,
                                        error: Some(json!({
                                            "code": -1,
                                            "message": e
                                        })),
                                    },
                                },
                                Err(e) => McpResponse {
                                    jsonrpc: "2.0".to_string(),
                                    id: request.id,
                                    result: None,
                                    error: Some(json!({
                                        "code": -1,
                                        "message": format!("Invalid arguments: {}", e)
                                    })),
                                },
                            }
                        } else {
                            McpResponse {
                                jsonrpc: "2.0".to_string(),
                                id: request.id,
                                result: None,
                                error: Some(json!({
                                    "code": -1,
                                    "message": "Missing arguments"
                                })),
                            }
                        }
                    } else {
                        McpResponse {
                            jsonrpc: "2.0".to_string(),
                            id: request.id,
                            result: None,
                            error: Some(json!({
                                "code": -1,
                                "message": "Unknown tool"
                            })),
                        }
                    }
                } else {
                    McpResponse {
                        jsonrpc: "2.0".to_string(),
                        id: request.id,
                        result: None,
                        error: Some(json!({
                            "code": -1,
                            "message": "Missing tool name"
                        })),
                    }
                }
            } else {
                McpResponse {
                    jsonrpc: "2.0".to_string(),
                    id: request.id,
                    result: None,
                    error: Some(json!({
                        "code": -1,
                        "message": "Missing parameters"
                    })),
                }
            }
        }
        _ => McpResponse {
            jsonrpc: "2.0".to_string(),
            id: request.id,
            result: None,
            error: Some(json!({
                "code": -32601,
                "message": "Method not found"
            })),
        },
    }
}

#[tokio::main]
async fn main() -> io::Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }

        match serde_json::from_str::<McpRequest>(&line) {
            Ok(request) => {
                let response = handle_request(request);
                let response_json = serde_json::to_string(&response).unwrap();
                writeln!(stdout, "{}", response_json)?;
                stdout.flush()?;
            }
            Err(e) => {
                let error_response = McpResponse {
                    jsonrpc: "2.0".to_string(),
                    id: None,
                    result: None,
                    error: Some(json!({
                        "code": -32700,
                        "message": format!("Parse error: {}", e)
                    })),
                };
                let response_json = serde_json::to_string(&error_response).unwrap();
                writeln!(stdout, "{}", response_json)?;
                stdout.flush()?;
            }
        }
    }

    Ok(())
}
