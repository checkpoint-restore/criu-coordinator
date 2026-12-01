/*
 * Copyright (c) 2023 University of Oxford.
 * Copyright (c) 2023 Red Hat, Inc.
 * All rights reserved.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 *
 */

use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::{num::NonZeroU32, sync::mpsc, thread, time::Duration};
use std::fs;
use json::object;
use log::*;

use crate::cli::{DEFAULT_ADDRESS, DEFAULT_PORT};
use crate::constants::*;
use crate::pipeline::streamer::streamer;
use std::{collections::HashMap, env, path::PathBuf};

use config::Config;

const ENV_TIMEOUT: &str = "CRIU_COORDINATOR_TIMEOUT";
const DEFAULT_TIMEOUT_SECS: u64 = 120;


pub struct ClientConfig {
    log_file: String,
    address: String,
    port: String,
    id: String,
    dependencies: String,
}

impl ClientConfig {
    fn new(log_file: String, address: String, port: String, id: String, dependencies: String) -> Self {
        ClientConfig {
            log_file,
            address,
            port,
            id,
            dependencies,
        }
    }

    pub fn get_log_file(&self) -> &str {
        &self.log_file
    }

    pub fn get_address(&self) -> &str {
        &self.address
    }

    pub fn get_port(&self) -> &str {
        &self.port
    }

    pub fn get_id(&self) -> &str {
        &self.id
    }

    pub fn get_dependencies(&self) -> &str {
        &self.dependencies
    }
}

const CONFIG_KEY_ID: &str = "id";
const CONFIG_KEY_DEPS: &str = "dependencies";
const CONFIG_KEY_ADDR: &str = "address";
const CONFIG_KEY_PORT: &str = "port";
const CONFIG_KEY_LOG: &str = "log-file";

/// Load action-hook configuration, or return `None` when this process does not
/// participate in coordinated checkpoint/restore.
pub fn load_config_file<P: AsRef<Path>>(images_dir: P, action: &str) -> Option<ClientConfig> {
    let global_config_file = PathBuf::from("/etc/criu").join(Path::new(CONFIG_FILE));
    load_config_file_with(
        images_dir.as_ref(),
        action,
        &global_config_file,
        discover_process_id,
    )
}

fn load_config_file_with<F>(
    images_dir: &Path,
    action: &str,
    global_config_file: &Path,
    discover_id: F,
) -> Option<ClientConfig>
where
    F: FnOnce() -> String,
{
    let local_config_file = images_dir.join(Path::new(CONFIG_FILE));

    // Handle per-process configuration workflow
    if local_config_file.is_file() {
        // Example of per-process config file:
        // {
        //    "id": "A",
        //    "dependencies": "B:C",
        //    "address": "127.0.0.1",
        //    "port": "8080",
        //    "log-file": "/var/log/criu-coordinator.log"
        // }
        let settings = Config::builder().add_source(config::File::from(local_config_file)).build().unwrap();
        let settings_map = settings.try_deserialize::<HashMap<String, String>>().unwrap();

        return Some(ClientConfig::new(
            settings_map.get(CONFIG_KEY_LOG).cloned().unwrap_or_else(|| "-".to_string()),
            settings_map.get(CONFIG_KEY_ADDR).cloned().unwrap_or_else(|| DEFAULT_ADDRESS.to_string()),
            settings_map.get(CONFIG_KEY_PORT).cloned().unwrap_or_else(|| DEFAULT_PORT.to_string()),
            settings_map.get(CONFIG_KEY_ID).unwrap().clone(),
            settings_map.get(CONFIG_KEY_DEPS).cloned().unwrap_or_default(),
        ));
    }

    // A restore without per-checkpoint configuration belongs to a process that
    // did not participate in coordination during dump. The global configuration
    // may still be installed, so its presence cannot determine participation.
    if is_restore_action(action) {
        return None;
    }

    // The following allows us to load global config files from /etc/criu.
    // This is useful for example when we want to use the same config file
    // for multiple containers.
    // Example of global config file:
    // {
    //    "address": "127.0.0.1",
    //    "port": "8080",
    //    "log-file": "/var/log/criu-coordinator.log",
    //    "dependencies": {
    //        "A": ["B", "C"],
    //        "B": ["C", "A"],
    //        "C": ["A"]
    //    }
    // }
    // Where dependencies is a map of IDs (e.g: container IDs) to a list of dependencies.
    if !global_config_file.is_file() {
        return None;
    }

    let global_settings = Config::builder().add_source(config::File::from(global_config_file.to_path_buf())).build().unwrap();
    let global_map = global_settings.try_deserialize::<HashMap<String, config::Value>>().unwrap();

    let address = global_map.get(CONFIG_KEY_ADDR).map(|v| v.clone().into_string().unwrap()).unwrap_or_else(|| DEFAULT_ADDRESS.to_string());
    let port = global_map.get(CONFIG_KEY_PORT).map(|v| v.clone().into_string().unwrap()).unwrap_or_else(|| DEFAULT_PORT.to_string());
    let log_file = global_map.get(CONFIG_KEY_LOG).map(|v| v.clone().into_string().unwrap()).unwrap_or_else(|| "-".to_string());

    if is_dump_action(action) {
        let deps_map: HashMap<String, Vec<String>> = global_map
            .get(CONFIG_KEY_DEPS)
            .unwrap_or_else(|| panic!("'{}' map is missing in global config", CONFIG_KEY_DEPS))
            .clone().into_table().unwrap()
            .into_iter().map(|(k, v)| {
                let deps = v.into_array().unwrap().into_iter().map(|val| val.into_string().unwrap()).collect();
                (k, deps)
            }).collect();

        let id = discover_id();

        let dependencies = match find_dependencies_in_global_config(&deps_map, &id) {
            Ok(deps) => deps,
            Err(_) => {
                // Container not found in dependency config — not participating
                // in coordinated checkpoint.
                return None;
            }
        };

        let config = ClientConfig::new(log_file, address, port, id, dependencies);
        if action == ACTION_PRE_DUMP || action == ACTION_PRE_STREAM {
            write_checkpoint_config(images_dir, &config);
        }
        Some(config)
    } else {
        None
    }
}

fn discover_process_id() -> String {
    let pid_str = env::var(ENV_INIT_PID)
        .unwrap_or_else(|_| panic!("{} not set", ENV_INIT_PID));
    let pid: u32 = pid_str.parse().expect("Invalid PID");

    // We first try to find a container ID.
    match find_container_id_from_pid(pid) {
        Ok(container_id) => container_id,
        Err(_) => {
            // If the PID is not in a container cgroup, we consider it a regular process.
            // We identify it by its process name from /proc/<pid>/comm.
            let process_name_path = format!("/proc/{pid}/comm");
            if let Ok(name) = fs::read_to_string(process_name_path) {
                name.trim().to_string()
            } else {
                // Fallback to using the PID as the ID if comm is unreadable
                pid.to_string()
            }
        }
    }
}

 /// Find containers dependencies by matching the discovered ID as a prefix of a key in the map
fn find_dependencies_in_global_config(
    deps_map: &HashMap<String, Vec<String>>,
    id: &str,
) -> Result<String, String> {
    let deps = deps_map
        .iter()
        .find(|(key, _)| id.starts_with(*key))
        .map(|(_, deps)| deps.join(":"))
        .ok_or_else(|| {
            format!("No dependency entry found for container ID matching '{id}'")
        })?;
    Ok(deps)
}

/// Find a container ID from the host PID by inspecting the process's cgroup.
fn find_container_id_from_pid(pid: u32) -> Result<String, String> {
    let cgroup_path = format!("/proc/{pid}/cgroup");
    let cgroup_content = fs::read_to_string(&cgroup_path)
        .map_err(|e| format!("Failed to read {cgroup_path}: {e}"))?;

    let mut container_id: Option<String> = None;
    for line in cgroup_content.lines() {
        if line.len() < 64 {
            continue;
        }
        for i in 0..=(line.len() - 64) {
            let potential_id = &line[i..i + 64];
            if potential_id.chars().all(|c| c.is_ascii_hexdigit()) {
                let is_start = i == 0 || !line.chars().nth(i - 1).unwrap().is_ascii_hexdigit();
                let is_end = (i + 64 == line.len())
                    || !line.chars().nth(i + 64).unwrap().is_ascii_hexdigit();
                if is_start && is_end {
                    container_id = Some(potential_id.to_string());
                }
            }
        }
    }

    container_id.ok_or_else(|| {
        format!("Could not find container ID from cgroup file for PID {pid}")
    })
}

/// Write per-checkpoint configuration file into the checkpoint images directory.
fn write_checkpoint_config(img_dir: &Path, config: &ClientConfig) {
    let config_path = img_dir.join(CONFIG_FILE);
    let content = object!{
        CONFIG_KEY_ID => config.get_id(),
        CONFIG_KEY_DEPS => config.get_dependencies(),
        CONFIG_KEY_ADDR => config.get_address(),
        CONFIG_KEY_PORT => config.get_port(),
        CONFIG_KEY_LOG => config.get_log_file(),
    }.dump();

    fs::write(&config_path, content)
        .unwrap_or_else(|_| panic!("Failed to write checkpoint config file to {:?}", config_path))
}


pub fn is_dump_action(action: &str) -> bool {
    matches!(action, ACTION_PRE_DUMP | ACTION_NETWORK_LOCK | ACTION_POST_DUMP | ACTION_PRE_STREAM)
}

pub fn is_restore_action(action: &str) -> bool {
    matches!(action, ACTION_PRE_RESTORE | ACTION_POST_RESTORE | ACTION_NETWORK_UNLOCK | ACTION_POST_RESUME)
}

fn control_timeout() -> io::Result<Duration> {
    match env::var(ENV_TIMEOUT) {
        Ok(value) => value.parse::<NonZeroU32>()
            .map(|seconds| Duration::from_secs(u64::from(seconds.get())))
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput,
                format!("{ENV_TIMEOUT} must be a positive number of seconds"))),
        Err(env::VarError::NotPresent) => Ok(Duration::from_secs(DEFAULT_TIMEOUT_SECS)),
        Err(e) => Err(io::Error::new(io::ErrorKind::InvalidInput, e)),
    }
}

fn request_ack(server_address: &str, request: &str) -> io::Result<TcpStream> {
    let mut stream = TcpStream::connect(server_address)?;
    stream.write_all(request.as_bytes())?;

    let mut response = [0; 128];
    let mut used = 0;
    loop {
        let size = stream.read(&mut response[used..])?;
        if size == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof,
                "coordinator disconnected before acknowledging the request"));
        }
        used += size;
        let reply = &response[..used];
        if reply == MESSAGE_ACK.as_bytes() {
            return Ok(stream);
        }
        if !MESSAGE_ACK.as_bytes().starts_with(reply) {
            return Err(io::Error::new(io::ErrorKind::InvalidData,
                format!("Server responded with: {}", String::from_utf8_lossy(reply))));
        }
    }
}

pub fn run_client(address: &str, port: u16, id: &str, deps: &str, action: &str, images_dir: &Path, enable_streaming: bool) -> io::Result<()> {
    let timeout = control_timeout()?;
    let server_address = format!("{address}:{port}");
    let request = object!{ id: id, action: action, dependencies: deps };
    let request = match env::var(ENV_ATTEMPT_ID) {
        Ok(attempt) if attempt.is_empty() => {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty coordinator attempt ID"));
        }
        Ok(attempt) => object!{ version: ATTEMPT_PROTOCOL_VERSION, attempt_id: attempt, request: request },
        Err(env::VarError::NotPresent) => request,
        Err(err) => return Err(io::Error::new(io::ErrorKind::InvalidInput, err)),
    }.dump();
    info!("Connecting to {server_address} using action {action}");

    // Bound name resolution, connect, write and the entire reply together. On
    // timeout the hook exits, closing any socket still owned by the worker.
    let (sender, receiver) = mpsc::channel();
    let worker = thread::spawn(move || {
        let _ = sender.send(request_ack(&server_address, &request));
    });
    let result = receiver.recv_timeout(timeout).map_err(|err| match err {
        mpsc::RecvTimeoutError::Timeout => io::Error::new(io::ErrorKind::TimedOut,
            format!("coordinator request timed out after {} seconds", timeout.as_secs())),
        mpsc::RecvTimeoutError::Disconnected => io::Error::other("coordinator request interrupted"),
    })?;
    // The streamer forks, so finish the control thread before starting it.
    worker.join().map_err(|_| io::Error::other("coordinator request interrupted"))?;
    let mut stream = result?;
    info!("Server responded with: {MESSAGE_ACK}");
    if enable_streaming {
        streamer(&mut stream, images_dir, timeout)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::{tempdir, TempDir};

    fn test_paths() -> (TempDir, PathBuf, PathBuf) {
        let test_dir = tempdir().unwrap();
        let images_dir = test_dir.path().join("images");
        fs::create_dir(&images_dir).unwrap();
        let global_config_file = test_dir.path().join("global.json");
        (test_dir, images_dir, global_config_file)
    }

    fn write_global_config(path: &Path, dependencies: &str) {
        let config = format!(
            r#"{{
                "address": "192.0.2.1",
                "port": "4242",
                "log-file": "global.log",
                "dependencies": {dependencies}
            }}"#
        );
        fs::write(path, config).unwrap();
    }

    #[test]
    fn restore_without_local_config_skips_coordination_when_global_config_exists() {
        let (_test_dir, images_dir, global_config_file) = test_paths();
        write_global_config(&global_config_file, r#"{"listed": []}"#);

        let config = load_config_file_with(
            &images_dir,
            ACTION_PRE_RESTORE,
            &global_config_file,
            || panic!("restore must not rediscover an ID"),
        );

        assert!(config.is_none());
    }

    #[test]
    fn restore_with_local_config_participates() {
        let (_test_dir, images_dir, global_config_file) = test_paths();
        write_global_config(&global_config_file, r#"{"global": []}"#);
        fs::write(
            images_dir.join(CONFIG_FILE),
            r#"{
                "id": "local",
                "dependencies": "peer",
                "address": "192.0.2.2",
                "port": "4343",
                "log-file": "local.log"
            }"#,
        )
        .unwrap();

        let config = load_config_file_with(
            &images_dir,
            ACTION_PRE_RESTORE,
            &global_config_file,
            || panic!("restore must not rediscover an ID"),
        )
        .unwrap();

        assert_eq!(config.get_id(), "local");
        assert_eq!(config.get_dependencies(), "peer");
        assert_eq!(config.get_address(), "192.0.2.2");
        assert_eq!(config.get_port(), "4343");
        assert_eq!(config.get_log_file(), "local.log");
    }

    #[test]
    fn dump_without_global_config_skips_coordination() {
        let (_test_dir, images_dir, global_config_file) = test_paths();

        let config = load_config_file_with(
            &images_dir,
            ACTION_PRE_DUMP,
            &global_config_file,
            || panic!("a missing global config must not require an ID"),
        );

        assert!(config.is_none());
    }

    #[test]
    fn dump_for_unlisted_process_skips_coordination() {
        let (_test_dir, images_dir, global_config_file) = test_paths();
        write_global_config(&global_config_file, r#"{"listed": []}"#);

        let config = load_config_file_with(
            &images_dir,
            ACTION_PRE_DUMP,
            &global_config_file,
            || "unlisted".to_string(),
        );

        assert!(config.is_none());
        assert!(!images_dir.join(CONFIG_FILE).exists());
    }

    #[test]
    fn dump_for_listed_process_writes_local_config() {
        let (_test_dir, images_dir, global_config_file) = test_paths();
        write_global_config(
            &global_config_file,
            r#"{"container": ["peer-a", "peer-b"]}"#,
        );

        let config = load_config_file_with(
            &images_dir,
            ACTION_PRE_DUMP,
            &global_config_file,
            || "container-123".to_string(),
        )
        .unwrap();

        assert_eq!(config.get_id(), "container-123");
        assert_eq!(config.get_dependencies(), "peer-a:peer-b");
        assert_eq!(config.get_address(), "192.0.2.1");
        assert_eq!(config.get_port(), "4242");
        assert_eq!(config.get_log_file(), "global.log");
        let restored = load_config_file_with(&images_dir, ACTION_PRE_RESTORE, &global_config_file,
            || panic!("restore must use the saved configuration")).unwrap();
        assert_eq!(restored.get_address(), config.get_address());
        assert_eq!(restored.get_port(), config.get_port());
        assert_eq!(restored.get_log_file(), config.get_log_file());
        assert_eq!(restored.get_id(), config.get_id());
        assert_eq!(restored.get_dependencies(), config.get_dependencies());
    }
}
