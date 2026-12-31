use crate::error::TransportError;
pub const MAX_NOISE_CHUNK_PAYLOAD: usize = 65_489;
pub const MAX_NOISE_CHUNKS: usize = 256;
pub const MAX_ASSEMBLY_BYTES: usize = 16 * 1024 * 1024;

pub const SERVICE_DAEMON: u64 = 0;
pub const SERVICE_SENTINEL: u64 = 1;

pub fn varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(10);
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return out;
        }
        out.push(byte | 0x80);
    }
}

pub fn tag(field: u32, wire_type: u8) -> Vec<u8> {
    varint(((field as u64) << 3) | wire_type as u64)
}

pub fn f_varint(field: u32, value: u64) -> Vec<u8> {
    let mut out = tag(field, 0);
    out.extend_from_slice(&varint(value));
    out
}

pub fn f_bytes(field: u32, value: &[u8]) -> Vec<u8> {
    let mut out = tag(field, 2);
    out.extend_from_slice(&varint(value.len() as u64));
    out.extend_from_slice(value);
    out
}

pub fn f_string(field: u32, value: &str) -> Vec<u8> {
    f_bytes(field, value.as_bytes())
}

pub fn f_bool(field: u32, value: bool) -> Vec<u8> {
    f_varint(field, if value { 1 } else { 0 })
}

fn read_varint(data: &[u8], mut pos: usize) -> Result<(u64, usize), TransportError> {
    let mut value = 0u64;
    let mut shift = 0u32;
    loop {
        if pos >= data.len() {
            return Err(TransportError::protocol("protobuf: truncated varint"));
        }
        let byte = data[pos];
        pos += 1;
        value |= ((byte & 0x7f) as u64) << shift;
        if byte & 0x80 == 0 {
            return Ok((value, pos));
        }
        shift += 7;
        if shift > 63 {
            return Err(TransportError::protocol("protobuf: varint too long"));
        }
    }
}

pub enum Field<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
    Fixed32,
    Fixed64,
}

pub fn fields(data: &[u8]) -> Result<Vec<(u32, Field<'_>)>, TransportError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let (key, next) = read_varint(data, pos)?;
        pos = next;
        let field = (key >> 3) as u32;
        let wire_type = (key & 0x07) as u8;
        match wire_type {
            0 => {
                let (value, next) = read_varint(data, pos)?;
                pos = next;
                out.push((field, Field::Varint(value)));
            }
            1 => {
                if pos + 8 > data.len() {
                    return Err(TransportError::protocol("protobuf: truncated fixed64"));
                }
                out.push((field, Field::Fixed64));
                pos += 8;
            }
            2 => {
                let (len, next) = read_varint(data, pos)?;
                pos = next;
                let end = pos + len as usize;
                if end > data.len() {
                    return Err(TransportError::protocol(
                        "protobuf: truncated length-delimited field",
                    ));
                }
                out.push((field, Field::Bytes(&data[pos..end])));
                pos = end;
            }
            5 => {
                if pos + 4 > data.len() {
                    return Err(TransportError::protocol("protobuf: truncated fixed32"));
                }
                out.push((field, Field::Fixed32));
                pos += 4;
            }
            other => {
                return Err(TransportError::protocol(format!(
                    "protobuf: unsupported wire type {other}"
                )))
            }
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct Header {
    pub key: String,
    pub value: String,
}

impl Header {
    pub fn new(key: &str, value: &str) -> Self {
        Self {
            key: key.to_string(),
            value: value.to_string(),
        }
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = f_string(1, &self.key);
        out.extend_from_slice(&f_string(2, &self.value));
        out
    }
}

pub struct ApplicationRequest {
    pub verb: String,
    pub path: String,
    pub headers: Vec<Header>,
    pub body: Vec<u8>,
    pub end_body: bool,
}

impl ApplicationRequest {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = f_string(1, &self.verb);
        out.extend_from_slice(&f_string(2, &self.path));
        for header in &self.headers {
            out.extend_from_slice(&f_bytes(3, &header.encode()));
        }
        if !self.body.is_empty() {
            out.extend_from_slice(&f_bytes(4, &self.body));
        }
        out.extend_from_slice(&f_bool(5, self.end_body));
        out
    }
}

#[derive(Debug, Clone, Default)]
pub struct ApplicationResponse {
    pub status: u32,
    pub headers: Vec<Header>,
    pub body: Vec<u8>,
    pub end_body: bool,
}

impl ApplicationResponse {
    pub fn decode(data: &[u8]) -> Result<Self, TransportError> {
        let mut response = ApplicationResponse::default();
        for (field, value) in fields(data)? {
            match (field, value) {
                (1, Field::Varint(status)) => response.status = status as u32,
                (2, Field::Bytes(inner)) => {
                    let mut key = String::new();
                    let mut val = String::new();
                    for (f2, v2) in fields(inner)? {
                        match (f2, v2) {
                            (1, Field::Bytes(raw)) => {
                                key = String::from_utf8_lossy(raw).into_owned()
                            }
                            (2, Field::Bytes(raw)) => {
                                val = String::from_utf8_lossy(raw).into_owned()
                            }
                            _ => {}
                        }
                    }
                    response.headers.push(Header { key, value: val });
                }
                (3, Field::Bytes(body)) => response.body.extend_from_slice(body),
                (4, Field::Varint(flag)) => response.end_body = flag != 0,
                _ => {}
            }
        }
        Ok(response)
    }
}

pub enum FramePayload {
    Response(ApplicationResponse),
    BodyChunk { data: Vec<u8>, end_body: bool },
    Reset { code: u64, reason: String },
}

pub struct ServiceFrame {
    pub stream_id: i64,
    pub payload: FramePayload,
}

pub fn encode_service_frame_request(stream_id: i64, request: &ApplicationRequest) -> Vec<u8> {
    let mut out = f_varint(1, stream_id as u64);
    out.extend_from_slice(&f_bytes(2, &request.encode()));
    out
}

pub fn decode_service_frame(data: &[u8]) -> Result<ServiceFrame, TransportError> {
    let mut stream_id = 0i64;
    let mut payload: Option<FramePayload> = None;
    for (field, value) in fields(data)? {
        match (field, value) {
            (1, Field::Varint(raw)) => stream_id = raw as i64,
            (3, Field::Bytes(raw)) => {
                payload = Some(FramePayload::Response(ApplicationResponse::decode(raw)?))
            }
            (4, Field::Bytes(raw)) => {
                let mut chunk_data = Vec::new();
                let mut end_body = false;
                for (f2, v2) in fields(raw)? {
                    match (f2, v2) {
                        (1, Field::Bytes(bytes)) => chunk_data.extend_from_slice(bytes),
                        (2, Field::Varint(flag)) => end_body = flag != 0,
                        _ => {}
                    }
                }
                payload = Some(FramePayload::BodyChunk {
                    data: chunk_data,
                    end_body,
                });
            }
            (5, Field::Bytes(raw)) => {
                let mut code = 0u64;
                let mut reason = String::new();
                for (f2, v2) in fields(raw)? {
                    match (f2, v2) {
                        (1, Field::Varint(value)) => code = value,
                        (2, Field::Bytes(bytes)) => {
                            reason = String::from_utf8_lossy(bytes).into_owned()
                        }
                        _ => {}
                    }
                }
                payload = Some(FramePayload::Reset { code, reason });
            }
            _ => {}
        }
    }
    match payload {
        Some(payload) => Ok(ServiceFrame { stream_id, payload }),
        None => Err(TransportError::protocol(
            "protobuf: service frame has no payload",
        )),
    }
}

pub fn encode_service_request(service: u64, service_frame: &[u8]) -> Vec<u8> {
    let mut out = f_varint(1, service);
    out.extend_from_slice(&f_bytes(2, service_frame));
    out
}

pub fn decode_service_response(data: &[u8]) -> Result<Vec<u8>, TransportError> {
    for (field, value) in fields(data)? {
        if let (1, Field::Bytes(raw)) = (field, value) {
            return Ok(raw.to_vec());
        }
    }
    Err(TransportError::protocol(
        "protobuf: ServiceResponse has no payload",
    ))
}

pub struct NoiseChunk {
    pub chunk_id: i64,
    pub chunk_index: u32,
    pub total_chunks: u32,
    pub payload: Vec<u8>,
}

impl NoiseChunk {
    fn encode(&self) -> Vec<u8> {
        let mut out = f_varint(1, self.chunk_id as u64);
        out.extend_from_slice(&f_varint(2, self.chunk_index as u64));
        out.extend_from_slice(&f_varint(3, self.total_chunks as u64));
        out.extend_from_slice(&f_bytes(4, &self.payload));
        out
    }

    fn decode(data: &[u8]) -> Result<Self, TransportError> {
        let mut chunk = NoiseChunk {
            chunk_id: 0,
            chunk_index: 0,
            total_chunks: 1,
            payload: Vec::new(),
        };
        for (field, value) in fields(data)? {
            match (field, value) {
                (1, Field::Varint(raw)) => chunk.chunk_id = raw as i64,
                (2, Field::Varint(raw)) => chunk.chunk_index = raw as u32,
                (3, Field::Varint(raw)) => chunk.total_chunks = raw as u32,
                (4, Field::Bytes(raw)) => chunk.payload = raw.to_vec(),
                _ => {}
            }
        }
        Ok(chunk)
    }
}

pub fn split_noise_payload(data: &[u8]) -> Result<Vec<Vec<u8>>, TransportError> {
    let total = if data.is_empty() {
        1
    } else {
        data.len().div_ceil(MAX_NOISE_CHUNK_PAYLOAD)
    };
    if total > MAX_NOISE_CHUNKS {
        return Err(TransportError::noise(format!(
            "payload too large for Noise framing: {total} chunks (max {MAX_NOISE_CHUNKS})"
        )));
    }
    let chunk_id: i64 = rand::random();
    if data.is_empty() {
        return Ok(vec![NoiseChunk {
            chunk_id,
            chunk_index: 0,
            total_chunks: 1,
            payload: Vec::new(),
        }
        .encode()]);
    }
    let mut out = Vec::with_capacity(total);
    for index in 0..total {
        let start = index * MAX_NOISE_CHUNK_PAYLOAD;
        let end = usize::min(start + MAX_NOISE_CHUNK_PAYLOAD, data.len());
        out.push(
            NoiseChunk {
                chunk_id,
                chunk_index: index as u32,
                total_chunks: total as u32,
                payload: data[start..end].to_vec(),
            }
            .encode(),
        );
    }
    Ok(out)
}

type PendingChunks = (u32, Vec<Option<Vec<u8>>>, usize);

pub struct Reassembler {
    pending: std::collections::HashMap<i64, PendingChunks>,
}

impl Reassembler {
    pub fn new() -> Self {
        Self {
            pending: std::collections::HashMap::new(),
        }
    }

    pub fn feed(&mut self, raw: &[u8]) -> Result<Option<Vec<u8>>, TransportError> {
        let chunk = NoiseChunk::decode(raw)?;
        if chunk.total_chunks < 1 || chunk.total_chunks as usize > MAX_NOISE_CHUNKS {
            return Err(TransportError::noise(
                "noise chunk has invalid total_chunks",
            ));
        }
        if chunk.chunk_index >= chunk.total_chunks {
            return Err(TransportError::noise("noise chunk has invalid chunk_index"));
        }
        if chunk.payload.len() > MAX_NOISE_CHUNK_PAYLOAD {
            return Err(TransportError::noise("noise chunk payload too large"));
        }

        let entry = self.pending.entry(chunk.chunk_id).or_insert_with(|| {
            (
                chunk.total_chunks,
                vec![None; chunk.total_chunks as usize],
                0,
            )
        });
        if entry.0 != chunk.total_chunks {
            self.pending.remove(&chunk.chunk_id);
            return Err(TransportError::noise(
                "noise chunk has inconsistent total_chunks",
            ));
        }
        let slot = chunk.chunk_index as usize;
        if entry.1[slot].is_some() {
            self.pending.remove(&chunk.chunk_id);
            return Err(TransportError::noise("duplicate noise chunk"));
        }
        entry.2 += chunk.payload.len();
        if entry.2 > MAX_ASSEMBLY_BYTES {
            self.pending.remove(&chunk.chunk_id);
            return Err(TransportError::noise("noise assembly exceeded 16 MiB"));
        }
        let received = {
            entry.1[slot] = Some(chunk.payload);
            entry.1.iter().filter(|part| part.is_some()).count()
        };
        if received != chunk.total_chunks as usize {
            return Ok(None);
        }
        let (_, parts, _) = self.pending.remove(&chunk.chunk_id).expect("entry");
        let mut assembled = Vec::new();
        for part in parts {
            assembled.extend_from_slice(&part.unwrap_or_default());
        }
        Ok(Some(assembled))
    }
}

impl Default for Reassembler {
    fn default() -> Self {
        Self::new()
    }
}
