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

use std::{
    collections::HashMap,
    fs::create_dir_all,
    io::{self, BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    path::Path,
    sync::{Arc, Mutex, Condvar},
    thread, time::{Duration, Instant},
};

use serde::Deserialize;
use tempfile::NamedTempFile;
use crate::pipeline::read_token;
use log::*;

mod client_status;
use client_status::ClientStatus;

use crate::{constants::*, server::client_status::Operation};

const MAX_IMAGE_HEADER: u64 = 1024;
const MAX_REQUEST_SIZE: u64 = 128 * 1024;
const DEFAULT_IMAGES_DIR: &str = "/tmp/server-images";

#[derive(Clone)]
pub struct Server {
    pub address: String,
    pub port: u16,
    pub wait_timeout: u16,
    pub images_directory: String,
    clients: Arc<Mutex<HashMap<MemberId, ClientStatus>>>,
    container_dependencies: Arc<Mutex<HashMap<MemberId, Vec<String>>>>,
    pub notifier: Arc<Condvar>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct MemberId {
    attempt: Option<String>,
    name: String,
}

impl MemberId {
    fn peer(&self, name: &str) -> Self {
        Self { attempt: self.attempt.clone(), name: name.to_owned() }
    }
}

impl std::fmt::Display for MemberId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(attempt) = &self.attempt {
            write!(f, "{attempt}/")?;
        }
        f.write_str(&self.name)
    }
}

/// Client message representing client ID, action, and dependencies.
struct ClientMessage {
    id: MemberId,
    action: String,
    dependencies: Vec<String>,
    dependency_map: HashMap<String, Vec<String>>,
}

/// Start CRIU coordinator server
pub fn run_server(address: &str, port: u16, wait_timeout: u16) {
    let mut server = Server::new(address, port, wait_timeout);
    server.run();
}

impl Server {
    // Create a new instance of the Server struct.
    pub fn new(address: &str, port: u16, wait_timeout: u16) -> Self {
        Self {
            address: address.to_string(),
            port,
            wait_timeout,
            images_directory: DEFAULT_IMAGES_DIR.to_string(),
            clients: Arc::new(Mutex::new(HashMap::new())),
            container_dependencies: Arc::new(Mutex::new(HashMap::new())),
            notifier: Arc::new(Condvar::new()),
        }
    }

    // Start the server and listen for incoming connections.
    pub fn run(&mut self) {
        // Create the server socket and start listening for incoming connections.
        let server_address = format!("{}:{}", self.address, self.port);
        let listener_address: SocketAddr = server_address.parse().expect("Invalid server address");
        let listener =
            TcpListener::bind(listener_address).expect("Failed to bind server to address");

        info!("[==] Server listening on {server_address}");

        // Start accepting incoming connections and spawn a new thread to handle each connection.
        for stream in listener.incoming() {
            match stream {
                Ok(stream) => {
                    info!("[==] New client connected: {}", stream.peer_addr().unwrap());

                    let stream_clone = Arc::new(Mutex::new(stream));
                    let server = self.clone();

                    // Spawn a new thread to handle the client connection.
                    thread::spawn(move || {
                        server.handle_client(stream_clone);
                    });
                }
                Err(e) => {
                    error!("[!!] Failed to accept a connection: {e}");
                }
            }
        }
    }

    /// Handle a client connection.
    fn handle_client(&self, tcp_stream: Arc<Mutex<TcpStream>>) {
        info!("[>>] Receive client ID, action and dependencies");

        // Read the client message from the TCP stream.
        let client_msg = match self.read_message(&mut *tcp_stream.lock().unwrap()) {
            Some(msg) => msg,
            None => {
                error!("[!!] Failed to read client message");
                return;
            }
        };

        info!("[{}] [>>] ID: {}", client_msg.id, client_msg.id);
        info!("[{}] [>>] ACTION: {}", client_msg.id, client_msg.action);
        info!(
            "[{}] [>>] DEPENDENCIES: {}",
            client_msg.id,
            client_msg.dependencies.join(", ")
        );

        match client_msg.action.as_str() {
            ACTION_ADD_DEPENDENCIES if client_msg.id.name == "kubescr" => {
                self.handle_add_kubesrc_dependencies(&client_msg, &tcp_stream);
            }
            ACTION_POST_DUMP => {
                self.handle_post_dump(&client_msg, &tcp_stream);
            }
            ACTION_NETWORK_LOCK => {
                self.handle_network_lock(&client_msg, &tcp_stream);
            }
            ACTION_NETWORK_UNLOCK => {
                self.handle_network_unlock(&client_msg, &tcp_stream);
            }
            ACTION_POST_RESTORE | ACTION_POST_RESUME => {
                info!("[{}] [==] {} action received", client_msg.id, client_msg.action);
                // For these actions, we just acknowledge.
                self.send_response(&client_msg.id, MESSAGE_ACK, &tcp_stream);
            }
            _ => {
                // Default logic for pre-dump, pre-restore, etc.
                let mut response_message = self.get_response_message(&client_msg);
                if response_message == MESSAGE_ACK && !client_msg.dependencies.is_empty() && !self.wait_for_dependencies(&client_msg) {
                    response_message = MESSAGE_TIMEOUT;
                }

                if response_message == MESSAGE_ACK {
                    if let Some(x) = self.clients.lock().unwrap().get_mut(&client_msg.id) {
                        info!("[{}] [==] Client is ready", client_msg.id);
                        x.set_ready(true);
                    }
                    self.notifier.notify_all();
                    if !client_msg.dependencies.is_empty() && !self.wait_for_dependencies_readiness(&client_msg) {
                        response_message = MESSAGE_TIMEOUT;
                    }
                }
                if response_message == MESSAGE_TIMEOUT && client_msg.id.attempt.is_some()
                    && matches!(client_msg.action.as_str(), ACTION_PRE_DUMP | ACTION_PRE_STREAM | ACTION_PRE_RESTORE)
                {
                    self.clients.lock().unwrap().remove(&client_msg.id);
                    self.notifier.notify_all();
                }
                self.send_response(&client_msg.id, response_message, &tcp_stream);
                if client_msg.action == ACTION_PRE_STREAM && response_message == MESSAGE_ACK {
                    if let Err(err) = self.handle_pre_stream(&client_msg, &mut tcp_stream.lock().unwrap()) {
                        error!("[{}] Image transfer failed: {}", client_msg.id, err);
                    }
                }
            }
        }

        // Close TCP connection with client
        self.close_client_connection(&client_msg, tcp_stream);
    }

    fn read_message(&self, stream: impl Read) -> Option<ClientMessage> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Dependencies {
            Peers(String),
            Containers(HashMap<String, Vec<String>>),
        }

        #[derive(Deserialize)]
        struct Request {
            id: String,
            action: String,
            dependencies: Option<Dependencies>,
        }

        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Incoming {
            Attempt { version: u32, attempt_id: String, request: Request },
            Legacy(Request),
        }

        // Requests are JSON objects without a delimiter. The client waits for
        // our reply before writing anything else to this connection.
        let reader = BufReader::new(stream.take(MAX_REQUEST_SIZE));
        let (attempt, request) = match Incoming::deserialize(&mut serde_json::Deserializer::from_reader(reader)) {
            Ok(Incoming::Legacy(request)) => (None, request),
            Ok(Incoming::Attempt { version, attempt_id, request }) => {
                if version != ATTEMPT_PROTOCOL_VERSION {
                    error!("Unsupported coordinator protocol version {version}");
                    return None;
                }
                // Streamed images are stored by attempt and member.
                for component in [&attempt_id, &request.id] {
                    let path = Path::new(component);
                    if path.file_name() != Some(path.as_os_str()) {
                        error!("Attempt and member names must be single path components");
                        return None;
                    }
                }
                (Some(attempt_id), request)
            }
            Err(err) => {
                error!("Failed to read coordination request: {err}");
                return None;
            }
        };

        let id = MemberId { attempt, name: request.id };
        let register = id.name == "kubescr" && request.action == ACTION_ADD_DEPENDENCIES;
        let requested = request.dependencies.unwrap_or_else(|| Dependencies::Peers(String::new()));
        let (dependencies, dependency_map) = match requested {
            Dependencies::Containers(map) if register => (Vec::new(), map),
            Dependencies::Peers(ids) if !register => {
                let peers = if ids.is_empty() {
                    self.container_dependencies.lock().unwrap().get(&id).cloned().unwrap_or_default()
                } else {
                    ids.split(':').map(str::to_owned).collect()
                };
                (peers, HashMap::new())
            }
            _ => {
                error!("[{}] Invalid dependencies for {}", id, request.action);
                return None;
            }
        };

        Some(ClientMessage { id, action: request.action, dependencies, dependency_map })
    }

    /// Wait for all dependencies to reach a certain state.
    fn wait_for_dependencies_state<F>(&self, msg: &ClientMessage, check_state: F, state_name: &str) -> bool
        where
            F: Fn(&ClientStatus) -> bool,
    {
        info!("[{}] [==] Waiting for all dependencies to be {}", msg.id, state_name);
        let timeout_duration = Duration::from_secs(self.wait_timeout as u64);
        let start_time = Instant::now();

        for dependency in msg.dependencies.iter() {
            if dependency.is_empty() {
                continue;
            }
            info!("[{}] [==] Checking {} status of dependency: {}", msg.id, state_name, dependency);

            let key = msg.id.peer(dependency);
            let clients_lock = self.clients.lock().unwrap();

            let result = self.notifier.wait_timeout_while(
                clients_lock,
                timeout_duration.saturating_sub(start_time.elapsed()),
                |clients| {
                    !clients.get(&key).is_some_and(&check_state)
                }
            );

            match result {
                Ok((clients_lock, timeout_result)) => {
                    if timeout_result.timed_out() {
                        error!("[{}] [!!] Timeout waiting for dependency {} to be {}", msg.id, dependency, state_name);
                        return false;
                    }
                    if clients_lock.get(&key).is_some_and(&check_state) {
                        info!("[{}] [==] Dependency {} is {}", msg.id, dependency, state_name);
                    }
                }
                Err(_) => {
                    error!("[{}] [!!] Error waiting for dependency {} to be {}", msg.id, dependency, state_name);
                    return false;
                }
            }
        }
        true
    }

    /// Wait for all dependencies to connect.
    /// Returns true if all dependencies are connected, false if timeout occurs.
    fn wait_for_dependencies(&self, msg: &ClientMessage) -> bool {
        let timeout_duration = Duration::from_secs(self.wait_timeout as u64);
        let start_time = Instant::now();

        for dependency in msg.dependencies.iter() {
            if dependency.is_empty() {
                continue;
            }
            info!(
                "[{}] [==] Checking connection of dependency: {}",
                msg.id, dependency
            );

            let key = msg.id.peer(dependency);
            let clients_lock = self.clients.lock().unwrap();

            let result = self.notifier.wait_timeout_while(
                clients_lock,
                timeout_duration.saturating_sub(start_time.elapsed()),
                |clients| {
                    !clients.get(&key).is_some_and(|status| status.is_connected())
                }
            );

            match result {
                Ok((clients_lock, timeout_result)) => {
                    if timeout_result.timed_out() {
                        error!(
                            "[{}] [!!] Timeout waiting for dependency {} to connect",
                            msg.id, dependency
                        );
                        return false;
                    }
                    if let Some(status) = clients_lock.get(&key) {
                        if status.is_connected() {
                            info!("[{}] [==] Dependency {} connected", msg.id, dependency);
                        }
                    }
                }
                Err(_) => {
                    error!(
                        "[{}] [!!] Error waiting for dependency {} to connect",
                        msg.id, dependency
                    );
                    return false;
                }
            }
        }
        true
    }

    fn wait_for_dependencies_readiness(&self, msg: &ClientMessage) -> bool {
        self.wait_for_dependencies_state(msg, |s| s.is_ready(), "ready")
    }

    /// Handle adding dependencies for kubesrc client
    fn handle_add_kubesrc_dependencies(
        &self,
        msg: &ClientMessage,
        tcp_stream: &Arc<Mutex<TcpStream>>,
    ) {
        let mut container_dependencies_lock = self.container_dependencies.lock().unwrap();

        for (key, values) in &msg.dependency_map {
            let mut dependencies_vector = Vec::new();
            for dependency in values {
                if dependency != key {
                    dependencies_vector.push(dependency.clone());
                }
            }

            // Print debug information
            print!("key: {key} => ");
            for dependency in dependencies_vector.iter() {
                print!("{dependency}, ");
            }
            println!();

            container_dependencies_lock.insert(msg.id.peer(key), dependencies_vector);
        }

        // Respond with ACK
        self.send_response(&msg.id, MESSAGE_ACK, tcp_stream);
        self.close_client_connection(msg, tcp_stream.clone());
    }

    fn handle_network_lock(&self, msg: &ClientMessage, tcp_stream: &Arc<Mutex<TcpStream>>) {
        let mut response_message = self.get_response_message(msg);
        if response_message != MESSAGE_ACK {
            self.send_response(&msg.id, response_message, tcp_stream);
            self.close_client_connection(msg, tcp_stream.clone());
            return;
        }

        if !self.wait_for_dependencies(msg) {
            response_message = MESSAGE_TIMEOUT;
        }

        if response_message != MESSAGE_ACK {
            self.send_response(&msg.id, response_message, tcp_stream);
            self.close_client_connection(msg, tcp_stream.clone());
            return;
        }

        if let Some(x) = self.clients.lock().unwrap().get_mut(&msg.id) {
            info!("[{}] [==] Client network is locked", msg.id);
            x.set_network_locked();
        }
        self.notifier.notify_all();

        if !self.wait_for_dependencies_state(msg, |s| s.is_network_locked(), "network locked") {
            response_message = MESSAGE_TIMEOUT;
        }

        self.send_response(&msg.id, response_message, tcp_stream);
    }

    fn handle_network_unlock(&self, msg: &ClientMessage, tcp_stream: &Arc<Mutex<TcpStream>>) {
        if let Some(x) = self.clients.lock().unwrap().get_mut(&msg.id) {
            info!("[{}] [==] Client network is unlocked", msg.id);
            x.set_network_unlocked();
        }
        self.notifier.notify_all();

        let mut response_message = MESSAGE_ACK;
        if !self.wait_for_dependencies_state(msg, |s| s.is_network_unlocked(), "network unlocked") {
            response_message = MESSAGE_TIMEOUT;
        }

        self.send_response(&msg.id, response_message, tcp_stream);
    }

    /// Handle post-dump action
    fn handle_post_dump(&self, msg: &ClientMessage, tcp_stream: &Arc<Mutex<TcpStream>>) {
        info!(
            "[{}] [==] Wait for all dependencies to create local checkpoint",
            msg.id
        );

        let mut response_message = MESSAGE_ACK;

        {
            let mut clients_lock = self.clients.lock().unwrap();
            if let Some(status) = clients_lock.get_mut(&msg.id) {
                if !status.record_post_dump() {
                    response_message = MESSAGE_CHECKPOINT_EXISTS;
                }
            } else {
                error!(
                    "[!!] Client {} not found in clients_set during post-dump",
                    msg.id
                );
                response_message = MESSAGE_NOT_CONNECTED;
            }
        }
        self.notifier.notify_all();

        // Wait until all dependencies have also set their local_checkpoint.
        if response_message == MESSAGE_ACK {
            let timeout_duration = Duration::from_secs(self.wait_timeout as u64);
            let start_time = Instant::now();

            for dependency in msg.dependencies.iter() {
                info!(
                    "[{}] [==] Waiting for dependency {} to complete its local checkpoint",
                    msg.id, dependency
                );

                let key = msg.id.peer(dependency);
                let clients_lock = self.clients.lock().unwrap();

                let result = self.notifier.wait_timeout_while(
                    clients_lock,
                    timeout_duration.saturating_sub(start_time.elapsed()),
                    |clients| {
                        if let Some(dep_status) = clients.get(&key) {
                            !dep_status.has_local_checkpoint()
                        } else {
                            // In post-dump phase, dependency not found might have already completed and been removed
                            // so we assume it has completed.
                            false
                        }
                    }
                );

                match result {
                    Ok((_, timeout_result)) => {
                        if timeout_result.timed_out() {
                            error!(
                                "[{}] [!!] Timeout waiting for dependency {}",
                                msg.id, dependency
                            );
                            response_message = MESSAGE_TIMEOUT;
                            break;
                        }
                        info!(
                            "[{}] [==] Dependency {} has completed its local checkpoint",
                            msg.id, dependency
                        );
                    }
                    Err(_) => {
                        error!(
                            "[{}] [!!] Error waiting for dependency {}",
                            msg.id, dependency
                        );
                        response_message = MESSAGE_TIMEOUT;
                        break;
                    }
                }
            }
        }

        // Respond with ACK to indicate that all local checkpoints have been successful.
        self.send_response(&msg.id, response_message, tcp_stream);
    }

    fn handle_pre_stream(&self, msg: &ClientMessage, stream: &mut TcpStream) -> io::Result<()> {
        #[derive(Deserialize)]
        struct ImageHeader {
            img_name: String,
            img_size: serde_json::Value,
        }

        read_token(stream, MESSAGE_SYN)?;
        if let Some(client) = self.clients.lock().unwrap().get_mut(&msg.id) {
            client.set_stream_ready();
        }
        self.notifier.notify_all();
        let mut directory = Path::new(&self.images_directory).to_path_buf();
        if let Some(attempt) = &msg.id.attempt {
            directory = directory.join("attempts").join(attempt).join(&msg.id.name);
        }
        create_dir_all(&directory)?;
        stream.write_all(MESSAGE_ACK.as_bytes())?;

        // The sender puts the binary payload immediately after the JSON object.
        // Keep any bytes read ahead by the JSON parser for the payload.
        let mut reader = BufReader::new(stream);
        loop {
            if reader.fill_buf()?.first() == Some(&MESSAGE_SYN.as_bytes()[0]) {
                return read_token(&mut reader, MESSAGE_SYN);
            }
            let header = ImageHeader::deserialize(&mut serde_json::Deserializer::from_reader(
                (&mut reader).take(MAX_IMAGE_HEADER),
            ))?;
            let name = Path::new(&header.img_name);
            if name.file_name() != Some(name.as_os_str()) {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "expected an image filename"));
            }
            let size = header.img_size.as_u64()
                .or_else(|| header.img_size.as_str()?.trim().parse().ok())
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid image size"))?;
            info!("[{}] Receiving {} ({} bytes)", msg.id, header.img_name, size);
            let mut output = NamedTempFile::new_in(&directory)?;
            let received = io::copy(&mut (&mut reader).take(size), &mut output)?;
            if received != size {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof,
                    format!("{}: received {received} of {size} bytes", header.img_name)));
            }
            output.persist(directory.join(name))?;
            reader.get_mut().write_all(MESSAGE_IMG_ACK.as_bytes())?;
        }
    }

    fn get_response_message(&self, client_msg: &ClientMessage) -> &'static str {
        let mut clients_lock = self.clients.lock().unwrap();
        let action = client_msg.action.as_str();

        if client_msg.id.attempt.is_some()
            && matches!(action, ACTION_PRE_DUMP | ACTION_PRE_STREAM | ACTION_PRE_RESTORE)
            && clients_lock.contains_key(&client_msg.id)
        {
            return MESSAGE_ALREADY_CONNECTED;
        }
        match action {
            ACTION_PRE_DUMP | ACTION_PRE_STREAM => {
                info!(
                    "[{}] [==] Starting new DUMP operation with action '{}', (re)setting state.",
                    client_msg.id, action
                );
                clients_lock.insert(client_msg.id.clone(), ClientStatus::new(Operation::Dump));
                drop(clients_lock);
                self.notifier.notify_all();
                return MESSAGE_ACK;
            }
            ACTION_PRE_RESTORE => {
                info!(
                    "[{}] [==] Starting new RESTORE operation with action '{}', (re)setting state.",
                    client_msg.id, action
                );
                clients_lock.insert(client_msg.id.clone(), ClientStatus::new(Operation::Restore));
                drop(clients_lock);
                self.notifier.notify_all();
                return MESSAGE_ACK;
            }
            _ => {}
        }

        // For other actions, the client must already be known.
        if let Some(status) = clients_lock.get(&client_msg.id) {
            // Check for re-entrant actions that are not allowed.
            if action == ACTION_NETWORK_LOCK && status.is_network_locked() {
                 return MESSAGE_ALREADY_CONNECTED;
            }
            // We may need to add other state checks for other actions if needed
        } else {
            return MESSAGE_NOT_CONNECTED;
        }

        MESSAGE_ACK
    }

    fn send_response(
        &self,
        client_id: &MemberId,
        response_message: &str,
        tcp_stream: &Arc<Mutex<TcpStream>>,
    ) {
        info!("[{client_id}] [<<] Sending {response_message}");
        tcp_stream
            .lock()
            .unwrap()
            .write_all(response_message.as_bytes())
            .expect("Failed to send message");
    }

    fn close_client_connection(&self, msg: &ClientMessage, tcp_stream: Arc<Mutex<TcpStream>>) {
        if let Some(x) = self.clients.lock().unwrap().get_mut(&msg.id) {
            if x.is_connected() {
                if let Err(err) = tcp_stream.lock().unwrap().shutdown(std::net::Shutdown::Both) {
                    warn!("[{}] Failed to shut down connection: {err}", msg.id);
                }
                info!("[{}] [==] Client disconnected", msg.id);
            }
        }

        let mut clients = self.clients.lock().unwrap();
        let mut op_for_log: Option<Operation> = None;

        let is_complete = if let Some(status) = clients.get(&msg.id) {
            let action = msg.action.as_str();
            let operation = status.get_operation();
            op_for_log = Some(operation);

            match operation {
                Operation::Dump => {
                    // A dump operation is considered complete and state can be cleared
                    // only after post-dump or post-stream.
                    action == ACTION_POST_DUMP || action == ACTION_POST_STREAM
                }
                Operation::Restore => {
                    action == ACTION_POST_RESUME
                }
            }
        } else {
            false
        };

        if is_complete {
            let op = op_for_log.unwrap(); // Should be Some if is_complete is true
            clients.remove(&msg.id);
            info!(
                "[{}] [==] Client {} state removed after final action '{}' for {:?} operation",
                msg.id, msg.id, msg.action, op
            );
        }
        drop(clients);
        if is_complete && msg.id.attempt.is_some() {
            self.container_dependencies.lock().unwrap().remove(&msg.id);
        }
        self.notifier.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, net::Shutdown};
    use tempfile::TempDir;

    fn connect(server: &Server, request: &[u8]) -> (TcpStream, thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let server = server.clone();
        let handler = thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            server.handle_client(Arc::new(Mutex::new(stream)));
        });
        client.write_all(request).unwrap();
        assert_reply(&mut client, MESSAGE_ACK);
        (client, handler)
    }

    fn assert_reply(stream: &mut TcpStream, expected: &str) {
        let mut reply = vec![0; expected.len()];
        stream.read_exact(&mut reply).unwrap();
        assert_eq!(reply, expected.as_bytes());
    }

    fn stream_session() -> (TempDir, Server, TcpStream, thread::JoinHandle<()>) {
        let dir = tempfile::tempdir().unwrap();
        let mut server = Server::new("127.0.0.1", 0, 1);
        server.images_directory = dir.path().to_str().unwrap().to_owned();
        let (mut stream, handler) = connect(&server,
            br#"{"id":"worker","action":"pre-stream","dependencies":""}"#);
        stream.write_all(b"S").unwrap();
        stream.write_all(b"YN").unwrap();
        assert_reply(&mut stream, MESSAGE_ACK);
        (dir, server, stream, handler)
    }

    #[test]
    fn read_split_requests_and_registered_dependencies() {
        let server = Server::new("127.0.0.1", 0, 1);
        let (_, registration) = connect(&server,
            br#"{"id":"kubescr","action":"add-dependencies","dependencies":{"worker":["worker","peer"]}}"#);
        registration.join().unwrap();

        let first = &br#"{"id":"worker","action":"pre-"#[..];
        let rest = &br#"dump","dependencies":""}"#[..];
        let request = server.read_message(first.chain(rest)).unwrap();
        assert_eq!(request.id.name, "worker");
        assert_eq!(request.action, ACTION_PRE_DUMP);
        assert_eq!(request.dependencies, ["peer"]);
        assert!(server.read_message(first).is_none());
        let implicit = server.read_message(&br#"{"id":"worker","action":"pre-dump"}"#[..]).unwrap();
        assert_eq!(implicit.dependencies, request.dependencies);
    }

    #[test]
    fn attempts_keep_images_with_the_same_name() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = Server::new("127.0.0.1", 0, 1);
        server.images_directory = dir.path().to_str().unwrap().to_owned();
        for (attempt, member, data) in [("A", "leader", b'A'), ("B", "leader", b'B'), ("A", "peer", b'C')] {
            let request = serde_json::json!({
                "version": ATTEMPT_PROTOCOL_VERSION, "attempt_id": attempt,
                "request": {"id": member, "action": ACTION_PRE_STREAM}
            });
            let (mut stream, handler) = connect(&server, request.to_string().as_bytes());
            stream.write_all(MESSAGE_SYN.as_bytes()).unwrap();
            assert_reply(&mut stream, MESSAGE_ACK);
            stream.write_all(br#"{"img_name":"pages.img","img_size":1}"#).unwrap();
            stream.write_all(&[data]).unwrap();
            assert_reply(&mut stream, MESSAGE_IMG_ACK);
            stream.write_all(MESSAGE_SYN.as_bytes()).unwrap();
            handler.join().unwrap();
        }
        for (path, expected) in [("A/leader", b'A'), ("B/leader", b'B'), ("A/peer", b'C')] {
            assert_eq!(fs::read(dir.path().join("attempts").join(path).join("pages.img")).unwrap(), [expected]);
        }
    }

    #[test]
    fn dependency_registration_is_scoped_to_the_attempt() {
        let server = Server::new("127.0.0.1", 0, 1);
        let group = |attempt: &str, request: serde_json::Value| serde_json::json!({
            "version": ATTEMPT_PROTOCOL_VERSION, "attempt_id": attempt, "request": request
        }).to_string();
        let register = serde_json::json!({
            "id": "kubescr", "action": ACTION_ADD_DEPENDENCIES, "dependencies": {"leader": ["peer"]}
        });
        let (_, handler) = connect(&server, group("A", register).as_bytes());
        handler.join().unwrap();
        let hook = serde_json::json!({"id": "leader", "action": ACTION_PRE_DUMP});
        let a = server.read_message(group("A", hook.clone()).as_bytes()).unwrap();
        assert_eq!(a.dependencies, ["peer"]);
        let b = server.read_message(group("B", hook.clone()).as_bytes()).unwrap();
        assert!(b.dependencies.is_empty());
        let legacy = server.read_message(hook.to_string().as_bytes()).unwrap();
        assert!(legacy.dependencies.is_empty());
        assert!(server.read_message(group("", hook.clone()).as_bytes()).is_none());

        let start = serde_json::json!({"id": "peer", "action": ACTION_PRE_DUMP});
        let (_, handler) = connect(&server, group("A", start).as_bytes());
        handler.join().unwrap();
        let (_, handler) = connect(&server, group("A", hook.clone()).as_bytes());
        handler.join().unwrap();
        let peer_done = serde_json::json!({"id": "peer", "action": ACTION_POST_DUMP});
        let (_, handler) = connect(&server, group("A", peer_done).as_bytes());
        handler.join().unwrap();
        let done = serde_json::json!({"id": "leader", "action": ACTION_POST_DUMP});
        let (_, handler) = connect(&server, group("A", done).as_bytes());
        handler.join().unwrap();
        assert!(server.read_message(group("A", hook).as_bytes()).unwrap().dependencies.is_empty());
    }

    #[test]
    fn receive_images_and_post_dump_after_stream_ready() {
        let (dir, server, mut stream, handler) = stream_session();
        let (_, post_dump) = connect(&server,
            br#"{"id":"worker","action":"post-dump","dependencies":""}"#);
        post_dump.join().unwrap();

        stream.write_all(br#"{"img_name":"pages}"#).unwrap();
        stream.write_all(b".img\",\"img_size\":4}\0\xff{}").unwrap();
        assert_reply(&mut stream, MESSAGE_IMG_ACK);
        assert_eq!(fs::read(dir.path().join("pages}.img")).unwrap(), b"\0\xff{}");

        stream.write_all(br#"{"img_name":"empty.img","img_size":"0"}"#).unwrap();
        assert_reply(&mut stream, MESSAGE_IMG_ACK);
        assert_eq!(fs::metadata(dir.path().join("empty.img")).unwrap().len(), 0);
        stream.write_all(MESSAGE_SYN.as_bytes()).unwrap();
        handler.join().unwrap();
    }

    #[test]
    fn truncated_image_preserves_the_previous_file() {
        let (dir, _, mut stream, handler) = stream_session();
        let image = dir.path().join("pages.img");
        fs::write(&image, b"previous").unwrap();
        stream.write_all(br#"{"img_name":"pages.img","img_size":8}short"#).unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
        let mut reply = Vec::new();
        stream.read_to_end(&mut reply).unwrap();
        assert!(reply.is_empty());
        handler.join().unwrap();
        assert_eq!(fs::read(image).unwrap(), b"previous");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
