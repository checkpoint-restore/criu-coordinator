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

 //! This module is responsible for facilitating the transmission of CRIU images.

use json::object;

use log::*;
use std::{
    fs::{self, File},
    io::{self, Write},
    io::Error,
    os::fd::{AsFd, AsRawFd},
    path::Path,
    process::exit,
    net::TcpStream,
    collections::HashMap,
    rc::Rc,
    time::Duration,
    convert::TryFrom,
};
use nix::{
    sys::{epoll::EpollFlags, stat::Mode, sendfile::sendfile},
    fcntl::{openat, OFlag}
};

use super::{
    criu::StreamListener,
    monitor::{Monitor, MonitorType, ImageFile},
};
use crate::pipeline::unix_pipe::UnixPipe;

use crate::constants::{MESSAGE_ACK, MESSAGE_IMG_ACK, MESSAGE_SYN};
use super::read_token;

/// Fork into a new process
fn fork_process() -> io::Result<()> {
    match unsafe { libc::fork() } {
        // If fork returns an error
        -1 => {
            error!("Error forking process: {}", Error::last_os_error());
            exit(1);
        }
        // If this is the child process, continue
        0 => Ok(()),
        // If this is the parent process, exit
        _ => exit(0),
    }
}

/// Detach from the controlling terminal
fn detach_terminal() -> io::Result<()> {
    if unsafe { libc::setsid() } == -1 {
        error!("Error creating new session: {}", Error::last_os_error());
        exit(1);
    }
    Ok(())
}

/// Change working directory to root
fn change_working_dir() -> io::Result<()> {
    if let Err(err) = std::env::set_current_dir("/") {
        error!("Error changing working directory: {err}");
        exit(1);
    }
    Ok(())
}

/// Close standard file descriptors
fn close_std_file_descriptors() -> io::Result<()> {
    let dev_null = fs::OpenOptions::new().read(true).write(true).open("/dev/null")?;
    let dev_null_fd = dev_null.as_raw_fd();
    if unsafe { libc::dup2(dev_null_fd, libc::STDIN_FILENO) } == -1 {
        error!("Error reopening stdin: {}", Error::last_os_error());
        exit(1);
    }
    if unsafe { libc::dup2(dev_null_fd, libc::STDOUT_FILENO) } == -1 {
        error!("Error reopening stdout: {}", Error::last_os_error());
        exit(1);
    }
    if unsafe { libc::dup2(dev_null_fd, libc::STDERR_FILENO) } == -1 {
        error!("Error reopening stderr: {}", Error::last_os_error());
        exit(1);
    }
    Ok(())
}

/// Receive CRIU images locally and transfer them to the coordinator.
fn run_streamer(tcp_stream: &mut TcpStream, stream_listener: StreamListener, images_dir: File) -> io::Result<()> {
    // Accept connection with CRIU.
    let criu_connection = stream_listener.accept()?;

    info!("Initialize monitor for CRIU images");
    let mut monitor = Monitor::new()?;
    monitor.add(
        MonitorType::Criu(criu_connection),
        EpollFlags::EPOLLIN
    )?;

    let mut saved_images: HashMap<Rc<str>, File> = HashMap::new();

    let epoll_capacity = 8;
    while let Some((monitor_key, monitor_obj)) = monitor.poll(epoll_capacity)? {
        match monitor_obj {
            MonitorType::Criu(criu_connection) => {
                match criu_connection.read_next_file_request()? {
                    Some(filename) => {

                        let file_fd = openat(&images_dir, filename.as_bytes(), OFlag::O_RDWR | OFlag::O_CREAT | OFlag::O_TRUNC, Mode::S_IRUSR | Mode::S_IWUSR)?;
                        let output_file = File::from(file_fd);
                        info!("Request: {filename}");

                        let pipe = criu_connection.recv_pipe()?;
                        let image_file = ImageFile::new(filename, pipe, output_file);
                        monitor.add(
                            MonitorType::ImageFile(image_file),
                            EpollFlags::EPOLLIN
                        )?;
                    }
                    None => {
                        monitor.remove(monitor_key)?;
                    }
                }
            },
            MonitorType::ImageFile(img_file) => {
                info!("Receiving: {}", img_file.filename);
                if img_file.pipe.drain_img_file(&img_file.output_file)? {
                    let output_file = img_file.output_file.try_clone()?;
                    saved_images.insert(Rc::clone(&img_file.filename), output_file);
                    monitor.remove(monitor_key)?;
                }
            }
        }
    }

    info!("Local checkpoint complete");
    tcp_stream.write_all(MESSAGE_SYN.as_bytes())?;
    read_token(tcp_stream, MESSAGE_ACK)?;

    for (img_name, img_file) in saved_images.iter() {
        let size = img_file.metadata()?.len();
        let header = object!{ img_name: img_name.to_string(), img_size: size };
        tcp_stream.write_all(header.dump().as_bytes())?;

        let mut offset = 0;
        while (offset as u64) < size {
            let remaining = usize::try_from(size - offset as u64).unwrap_or(usize::MAX);
            let sent = sendfile(tcp_stream.as_fd(), img_file, Some(&mut offset), remaining)?;
            if sent == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof,
                    format!("{img_name} ended before its advertised size")));
            }
        }
        read_token(tcp_stream, MESSAGE_IMG_ACK)?;
    }
    tcp_stream.write_all(MESSAGE_SYN.as_bytes())?;
    info!("Checkpoint transfer complete");

    Ok(())
}

pub fn streamer(tcp_stream: &mut TcpStream, images_dir: &Path, timeout: Duration) -> io::Result<()> {
    fs::create_dir_all(images_dir)?;
    let listener = StreamListener::bind_for_checkpoint(images_dir)?;
    // CRIU can refer to the directory through its own /proc fd. Keep an
    // open descriptor so capture can finish after CRIU exits.
    let directory = File::open(images_dir)?;
    tcp_stream.set_read_timeout(Some(timeout))?;
    tcp_stream.set_write_timeout(Some(timeout))?;
    info!("Detaching from main thread");
    fork_process()?;
    detach_terminal()?;
    change_working_dir()?;
    close_std_file_descriptors()?;

    run_streamer(tcp_stream, listener, directory)
}