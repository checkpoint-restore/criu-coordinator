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

pub mod protobuf;
pub mod unix_pipe;
pub mod streamer;
pub mod monitor;
pub mod criu;
pub mod ord_by;

use std::io::{self, Read};

pub(crate) fn read_token(reader: &mut impl Read, expected: &str) -> io::Result<()> {
    let mut reply = vec![0; expected.len()];
    reader.read_exact(&mut reply)?;
    if reply != expected.as_bytes() {
        return Err(io::Error::new(io::ErrorKind::InvalidData,
            format!("expected {expected}, received {}", String::from_utf8_lossy(&reply))));
    }
    Ok(())
}
