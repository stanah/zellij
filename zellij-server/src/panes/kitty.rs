use std::collections::{HashMap, HashSet};

/// Kitty Graphics Protocol (KGP) support for zellij.
///
/// KGP uses APC sequences: ESC _ G <payload> ESC \
/// Since VTE's Perform trait does not provide an APC callback (SosPmApcString state
/// ignores all bytes), we intercept raw bytes before they reach the VTE parser.
///
/// Architecture: Dual-mode model.
/// - **Passthrough**: Forwards raw KGP chunks to the outer terminal with q=2 suppression.
/// - **ProxyTranslate**: Accumulates image data server-side, tracks placements, and
///   re-emits KGP commands to the outer terminal with viewport-aware positioning.

// ─── APC Pre-scanner ─────────────────────────────────────────────────────────
// Scans raw PTY bytes for KGP APC sequences and extracts them before VTE parsing.

#[derive(Debug, Clone, Default)]
pub struct ApcPreScanner {
    state: ApcScanState,
    buffer: Vec<u8>,
    /// True if the current APC starts with 'G' (KGP).
    is_kgp: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
enum ApcScanState {
    #[default]
    Ground,
    Esc,          // saw ESC (0x1b)
    ApcFirstByte, // just entered APC, next byte determines type
    ApcBody,      // inside APC body (after ESC _ G)
    ApcEsc,       // saw ESC inside APC body (potential ST = ESC \)
}

/// An event from the APC pre-scanner, preserving original byte order.
pub enum ApcScanEvent {
    /// Passthrough bytes to forward to VTE parser.
    Passthrough(Vec<u8>),
    /// A complete KGP payload (without ESC _ G prefix and ESC \ suffix).
    KittyPayload(Vec<u8>),
}

impl ApcPreScanner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Scan a chunk of bytes, returning interleaved passthrough and KGP events
    /// in their original order.
    pub fn scan(&mut self, bytes: &[u8]) -> Vec<ApcScanEvent> {
        let mut events: Vec<ApcScanEvent> = Vec::new();
        let mut passthrough = Vec::with_capacity(bytes.len());

        for &byte in bytes {
            match self.state {
                ApcScanState::Ground => {
                    if byte == 0x1b {
                        self.state = ApcScanState::Esc;
                    } else {
                        passthrough.push(byte);
                    }
                },
                ApcScanState::Esc => {
                    if byte == b'_' {
                        // APC start - flush passthrough before collecting APC
                        if !passthrough.is_empty() {
                            events
                                .push(ApcScanEvent::Passthrough(std::mem::take(&mut passthrough)));
                        }
                        self.state = ApcScanState::ApcFirstByte;
                        self.buffer.clear();
                        self.is_kgp = false;
                    } else {
                        // Not APC - pass through the ESC and this byte
                        passthrough.push(0x1b);
                        if byte == 0x1b {
                            self.state = ApcScanState::Esc;
                        } else {
                            passthrough.push(byte);
                            self.state = ApcScanState::Ground;
                        }
                    }
                },
                ApcScanState::ApcFirstByte => {
                    // First byte after ESC _ determines APC type
                    self.is_kgp = byte == b'G';
                    if byte == 0x1b {
                        self.state = ApcScanState::ApcEsc;
                    } else {
                        if !self.is_kgp {
                            self.buffer.push(byte);
                        }
                        self.state = ApcScanState::ApcBody;
                    }
                },
                ApcScanState::ApcBody => {
                    if byte == 0x1b {
                        self.state = ApcScanState::ApcEsc;
                    } else if self.is_kgp {
                        self.buffer.push(byte);
                    }
                },
                ApcScanState::ApcEsc => {
                    if byte == b'\\' {
                        // ST (String Terminator) - APC complete
                        if self.is_kgp {
                            let payload = std::mem::take(&mut self.buffer);
                            events.push(ApcScanEvent::KittyPayload(payload));
                        }
                        self.state = ApcScanState::Ground;
                    } else {
                        // ESC inside APC but not ST
                        if self.is_kgp {
                            self.buffer.push(0x1b);
                        }
                        if byte == 0x1b {
                            self.state = ApcScanState::ApcEsc;
                        } else {
                            if self.is_kgp {
                                self.buffer.push(byte);
                            }
                            self.state = ApcScanState::ApcBody;
                        }
                    }
                },
            }
        }

        // Flush remaining passthrough bytes
        if !passthrough.is_empty() {
            events.push(ApcScanEvent::Passthrough(passthrough));
        }

        events
    }
}

// ─── KGP Payload Parser ──────────────────────────────────────────────────────

/// Parsed key-value parameters from a KGP command.
#[derive(Debug, Clone, Default)]
pub struct KgpParams {
    /// Action: 't' (transmit), 'T' (transmit+display), 'q' (query), 'p' (put/display),
    /// 'f' (frame), 'a' (animate), 'd' (delete), 'c' (compose)
    pub action: Option<u8>,
    /// Image format: 24=RGB, 32=RGBA, 100=PNG
    pub format: Option<u32>,
    /// Transmission medium: 'd' (direct/inline), 'f' (file), 't' (temp file), 's' (shared memory)
    pub medium: Option<u8>,
    /// Image width in pixels
    pub width: Option<u32>,
    /// Image height in pixels
    pub height: Option<u32>,
    /// Image ID (client-assigned)
    pub image_id: Option<u32>,
    /// Image number (client-assigned, alternative to image_id)
    pub image_number: Option<u32>,
    /// Placement ID
    pub placement_id: Option<u32>,
    /// More data follows (1) or last chunk (0)
    pub more: Option<u8>,
    /// Compression: 'z' for zlib
    pub compression: Option<u8>,
    /// Display columns
    pub columns: Option<u32>,
    /// Display rows
    pub rows: Option<u32>,
    /// X offset in pixels within cell
    pub x_offset: Option<u32>,
    /// Y offset in pixels within cell
    pub y_offset: Option<u32>,
    /// Quiet mode: 0=verbose, 1=suppress OK, 2=suppress all
    pub quiet: Option<u8>,
    /// Cursor movement: 0=move after image, 1=don't move
    pub cursor_movement: Option<u8>,
    /// Delete action specifier
    pub delete: Option<u8>,
    /// Unicode placeholder
    pub unicode_placeholder: Option<u8>,
    /// z-index
    pub z_index: Option<i32>,
}

/// A parsed KGP command (parameters + optional base64 data).
#[derive(Debug, Clone)]
pub struct KgpCommand {
    pub params: KgpParams,
    pub data: Vec<u8>, // raw base64 data (not decoded)
}

/// Parse a KGP payload (after stripping leading 'G') into params and data.
/// Format: key=value,key=value,...;base64data
pub fn parse_kgp_payload(payload: &[u8]) -> KgpCommand {
    // Split at first ';' to separate params from data
    let (params_bytes, data_bytes) = match payload.iter().position(|&b| b == b';') {
        Some(pos) => (&payload[..pos], &payload[pos + 1..]),
        None => (payload, &[] as &[u8]),
    };

    let params = parse_kgp_params(params_bytes);
    KgpCommand {
        params,
        data: data_bytes.to_vec(),
    }
}

fn parse_kgp_params(bytes: &[u8]) -> KgpParams {
    let mut params = KgpParams::default();
    let params_str = std::str::from_utf8(bytes).unwrap_or("");

    for kv in params_str.split(',') {
        if let Some((key, value)) = kv.split_once('=') {
            match key {
                "a" => params.action = value.bytes().next(),
                "f" => params.format = value.parse().ok(),
                "t" => params.medium = value.bytes().next(),
                "s" => params.width = value.parse().ok(),
                "v" => params.height = value.parse().ok(),
                "i" => params.image_id = value.parse().ok(),
                "I" => params.image_number = value.parse().ok(),
                "p" => params.placement_id = value.parse().ok(),
                "m" => params.more = value.parse().ok(),
                "o" => params.compression = value.bytes().next(),
                "c" => params.columns = value.parse().ok(),
                "r" => params.rows = value.parse().ok(),
                "X" => params.x_offset = value.parse().ok(),
                "Y" => params.y_offset = value.parse().ok(),
                "q" => params.quiet = value.parse().ok(),
                "C" => params.cursor_movement = value.parse().ok(),
                "d" => params.delete = value.bytes().next(),
                "U" => params.unicode_placeholder = value.parse().ok(),
                "z" => params.z_index = value.parse().ok(),
                _ => {}, // unknown keys ignored
            }
        }
    }
    params
}

// ─── KGP State ──────────────────────────────────────────────────────────────

/// Operating mode for KGP support.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum KgpMode {
    /// Forward raw KGP chunks to the outer terminal (simple, no scroll/clip support).
    #[default]
    Passthrough,
    /// Accumulate image data server-side and re-emit with viewport-aware positioning.
    ProxyTranslate,
}

/// A stored KGP image (accumulated from chunked transfers).
#[derive(Debug, Clone)]
struct KittyImage {
    /// Raw base64-encoded data (all chunks concatenated). Re-sent to outer terminal as needed.
    raw_base64: Vec<u8>,
    /// Image format: 24=RGB, 32=RGBA, 100=PNG
    format: u32,
    /// Pixel width (from s= param, 0 if not specified)
    pixel_width: u32,
    /// Pixel height (from v= param, 0 if not specified)
    pixel_height: u32,
}

/// A placement of an image at a specific location in the scrollback buffer.
#[derive(Debug, Clone)]
struct KittyPlacement {
    image_id: u32,
    placement_id: u32,
    cell_x: usize,
    /// Y coordinate from scrollback buffer top (absolute row index).
    cell_y_from_scrollback_top: usize,
    columns: Option<u32>,
    rows: Option<u32>,
    z_index: i32,
}

/// Tracks what has been sent to the outer terminal so we can diff on scroll.
#[derive(Debug, Clone, Default)]
struct OuterTerminalState {
    /// Placements currently displayed on the outer terminal.
    /// Key: (image_id, placement_id), Value: (cell_x, cell_y) where it was displayed.
    active_placements: HashMap<(u32, u32), (usize, usize)>,
    /// Image IDs whose data has been transmitted to the outer terminal.
    transmitted_images: HashSet<u32>,
}

/// Grid-level state for KGP.
#[derive(Debug, Clone, Default)]
pub struct KittyImageGrid {
    /// Operating mode.
    mode: KgpMode,
    /// Pending chunked transfer image ID (to resolve continuation chunks without explicit ID).
    pending_transfer_id: Option<u32>,
    /// Quiet (q=) value from the first chunk of a pending transfer (passthrough mode).
    /// Used to determine whether to send OK response on the final chunk.
    pending_transfer_quiet: Option<u8>,
    /// Auto-assigned image ID counter (for images without explicit ID).
    next_auto_image_id: u32,
    /// Queue of KGP chunks to forward to the outer terminal during the next render.
    pending_forward: Vec<KittyImageChunk>,
    /// Known image IDs in passthrough mode (minimal metadata only).
    known_images: HashMap<u32, KittyImageMeta>,
    // ── ProxyTranslate mode fields ──
    /// Stored image data keyed by image_id.
    images: HashMap<u32, KittyImage>,
    /// Base64 data accumulator for multi-chunk transfers in progress.
    pending_transfer_base64: Vec<u8>,
    /// Params of the first chunk of a pending transfer (carries format, size, etc.).
    pending_transfer_params: Option<KgpParams>,
    /// Active placements keyed by (image_id, placement_id).
    placements: HashMap<(u32, u32), KittyPlacement>,
    /// Auto-assigned placement ID counter.
    next_auto_placement_id: u32,
    /// State of what the outer terminal currently shows (for diff-based scroll sync).
    outer_state: OuterTerminalState,
}

/// Minimal metadata for a transmitted image (passthrough mode only, no pixel data stored).
#[derive(Debug, Clone)]
struct KittyImageMeta {
    _image_id: u32,
}

/// Result from handle_command: optional response to send to the child process.
pub struct KgpHandleResult {
    pub response: Option<Vec<u8>>,
}

impl KittyImageGrid {
    pub fn new() -> Self {
        Self {
            next_auto_image_id: 1,
            next_auto_placement_id: 1,
            ..Default::default()
        }
    }

    pub fn set_mode(&mut self, mode: KgpMode) {
        self.mode = mode;
    }

    /// Process a raw KGP payload. The raw_payload is the original bytes from the APC scanner
    /// (without the ESC_G prefix and ESC\ suffix).
    /// Returns an optional response to send back to the child process PTY.
    pub fn handle_command(
        &mut self,
        cmd: KgpCommand,
        raw_payload: &[u8],
        cursor_cell_x: usize,
        cursor_cell_y_from_scrollback_top: usize,
    ) -> Option<Vec<u8>> {
        let action = cmd.params.action.unwrap_or(b't');

        match action {
            b't' | b'T' => {
                let medium = cmd.params.medium.unwrap_or(b'd');
                // Resolve non-direct media (file, temp file, shared memory) server-side
                let (resolved_cmd, resolved_payload);
                let (cmd_ref, payload_ref) = if medium != b'd' {
                    match Self::resolve_medium(&cmd) {
                        Some((new_cmd, new_payload)) => {
                            resolved_cmd = new_cmd;
                            resolved_payload = new_payload;
                            (&resolved_cmd, resolved_payload.as_slice())
                        },
                        None => {
                            log::error!(
                                "KGP: resolve_medium failed for medium={:?} i={:?}, data_len={}",
                                cmd.params.medium.map(|m| m as char),
                                cmd.params.image_id,
                                cmd.data.len(),
                            );
                            return Self::build_error_response(
                                &cmd.params,
                                "ENOENT:failed to resolve resource",
                            );
                        },
                    }
                } else {
                    (&cmd, raw_payload)
                };
                match self.mode {
                    KgpMode::Passthrough => self.handle_transmit_passthrough(
                        cmd_ref,
                        payload_ref,
                        cursor_cell_x,
                        cursor_cell_y_from_scrollback_top,
                    ),
                    KgpMode::ProxyTranslate => self.handle_transmit_proxy(
                        cmd_ref,
                        payload_ref,
                        cursor_cell_x,
                        cursor_cell_y_from_scrollback_top,
                    ),
                }
            },
            b'p' => {
                match self.mode {
                    KgpMode::Passthrough => {
                        self.forward_payload(
                            raw_payload,
                            cursor_cell_x,
                            cursor_cell_y_from_scrollback_top,
                        );
                    },
                    KgpMode::ProxyTranslate => {
                        self.handle_display_proxy(
                            &cmd,
                            cursor_cell_x,
                            cursor_cell_y_from_scrollback_top,
                        );
                    },
                }
                // Clients (e.g. kittage) expect an OK response for display commands
                // when quiet < 1. Unlike delete (a=d), which clients don't read responses for.
                let quiet = cmd.params.quiet.unwrap_or(0);
                if quiet < 1 {
                    Self::build_ok_response(&cmd.params)
                } else {
                    None
                }
            },
            b'd' => {
                self.handle_delete(&cmd, raw_payload);
                None
            },
            b'q' => self.handle_query(&cmd),
            _ => {
                // Forward other commands (animate, compose, etc.) to outer terminal
                self.forward_payload(
                    raw_payload,
                    cursor_cell_x,
                    cursor_cell_y_from_scrollback_top,
                );
                None
            },
        }
    }

    // ── ProxyTranslate mode methods ────────────────────────────────────────────

    /// Handle transmit command in proxy-translate mode.
    /// Accumulates base64 data across chunks; on the final chunk, stores the image
    /// and (for a=T) creates a placement. Forwards the complete image to the outer
    /// terminal as a single transfer.
    fn handle_transmit_proxy(
        &mut self,
        cmd: &KgpCommand,
        _raw_payload: &[u8],
        cursor_cell_x: usize,
        cursor_cell_y: usize,
    ) -> Option<Vec<u8>> {
        let image_id = cmd.params.image_id.unwrap_or_else(|| {
            if let Some(pending_id) = self.pending_transfer_id {
                pending_id
            } else {
                let id = self.next_auto_image_id;
                self.next_auto_image_id += 1;
                id
            }
        });

        let more = cmd.params.more.unwrap_or(0);

        // Accumulate base64 data
        self.pending_transfer_base64.extend_from_slice(&cmd.data);

        if more == 1 {
            // Intermediate chunk - save params from first chunk, track ID
            if self.pending_transfer_params.is_none() {
                self.pending_transfer_params = Some(cmd.params.clone());
            }
            self.pending_transfer_id = Some(image_id);
            return None;
        }

        // Final chunk (m=0) or single transfer
        let first_params = self
            .pending_transfer_params
            .take()
            .unwrap_or_else(|| cmd.params.clone());
        let accumulated_base64 = std::mem::take(&mut self.pending_transfer_base64);
        self.pending_transfer_id = None;

        // Store image
        let image = KittyImage {
            raw_base64: accumulated_base64,
            format: first_params.format.unwrap_or(32),
            pixel_width: first_params.width.unwrap_or(0),
            pixel_height: first_params.height.unwrap_or(0),
        };
        self.images.insert(image_id, image);

        // In ProxyTranslate mode, we don't emit directly to the outer terminal.
        // Instead, generate_viewport_diff() will handle transmission during drain.
        let action = first_params.action.unwrap_or(b't');

        // For a=T, create a placement (viewport diff will send it)
        if action == b'T' {
            let placement_id = first_params.placement_id.unwrap_or_else(|| {
                let id = self.next_auto_placement_id;
                self.next_auto_placement_id += 1;
                id
            });
            self.placements.insert(
                (image_id, placement_id),
                KittyPlacement {
                    image_id,
                    placement_id,
                    cell_x: cursor_cell_x,
                    cell_y_from_scrollback_top: cursor_cell_y,
                    columns: first_params.columns,
                    rows: first_params.rows,
                    z_index: first_params.z_index.unwrap_or(0),
                },
            );
        }

        // Track in known_images too (for passthrough compat)
        self.known_images.insert(
            image_id,
            KittyImageMeta {
                _image_id: image_id,
            },
        );

        // Respond to child process
        let quiet = first_params.quiet.unwrap_or(0);
        if quiet < 1 {
            Self::build_ok_response_with_id(image_id)
        } else {
            None
        }
    }

    /// Handle display (a=p) command in proxy-translate mode.
    /// Creates a new placement for an already-stored image.
    /// Actual outer terminal emission is handled by generate_viewport_diff().
    fn handle_display_proxy(
        &mut self,
        cmd: &KgpCommand,
        cursor_cell_x: usize,
        cursor_cell_y: usize,
    ) {
        let image_id = match cmd.params.image_id {
            Some(id) => id,
            None => return, // Can't display without an image ID
        };
        if !self.images.contains_key(&image_id) {
            return; // Image not stored
        }
        let placement_id = cmd.params.placement_id.unwrap_or_else(|| {
            let id = self.next_auto_placement_id;
            self.next_auto_placement_id += 1;
            id
        });
        self.placements.insert(
            (image_id, placement_id),
            KittyPlacement {
                image_id,
                placement_id,
                cell_x: cursor_cell_x,
                cell_y_from_scrollback_top: cursor_cell_y,
                columns: cmd.params.columns,
                rows: cmd.params.rows,
                z_index: cmd.params.z_index.unwrap_or(0),
            },
        );
    }

    // ── Passthrough mode methods ────────────────────────────────────────────────

    /// Handle transmit command with pass-through forwarding.
    /// Forwards ALL chunks (including intermediate m=1) to the outer terminal.
    /// Returns a response only for the final chunk (m=0).
    fn handle_transmit_passthrough(
        &mut self,
        cmd: &KgpCommand,
        raw_payload: &[u8],
        cursor_cell_x: usize,
        cursor_cell_y: usize,
    ) -> Option<Vec<u8>> {
        // Resolve image ID for continuation chunks
        let image_id = cmd.params.image_id.unwrap_or_else(|| {
            if let Some(pending_id) = self.pending_transfer_id {
                pending_id
            } else {
                let id = self.next_auto_image_id;
                self.next_auto_image_id += 1;
                id
            }
        });

        let more = cmd.params.more.unwrap_or(0);

        // Forward every chunk (both intermediate and final) to the outer terminal.
        self.forward_payload(raw_payload, cursor_cell_x, cursor_cell_y);

        if more == 1 {
            // Intermediate chunk - track pending transfer ID and quiet from first chunk
            self.pending_transfer_id = Some(image_id);
            if cmd.params.quiet.is_some() {
                self.pending_transfer_quiet = cmd.params.quiet;
            }
            return None;
        }

        // Final chunk (m=0) or single transfer
        self.pending_transfer_id = None;

        // Track that this image exists (for display commands)
        let action = cmd.params.action.unwrap_or(b't');
        if action == b'T' || cmd.params.action.is_none() {
            self.known_images.insert(
                image_id,
                KittyImageMeta {
                    _image_id: image_id,
                },
            );
        }

        // Respond to the child process for the final chunk.
        // Use quiet from this chunk, or fall back to the first chunk's quiet value.
        let quiet = cmd
            .params
            .quiet
            .or(self.pending_transfer_quiet.take())
            .unwrap_or(0);
        if quiet < 1 {
            Self::build_ok_response_with_id(image_id)
        } else {
            None
        }
    }

    /// Forward a raw KGP payload to the outer terminal, adding q=2 to suppress responses.
    fn forward_payload(&mut self, raw_payload: &[u8], cell_x: usize, cell_y: usize) {
        let modified = Self::add_quiet_to_payload(raw_payload);
        self.pending_forward.push(KittyImageChunk {
            cell_x,
            cell_y,
            image_id: 0,
            apc_payload: modified,
        });
    }

    /// Modify a raw KGP payload to add q=2 (suppress responses from outer terminal).
    /// Replaces any existing q= value or inserts q=2 before the ; separator.
    fn add_quiet_to_payload(raw_payload: &[u8]) -> Vec<u8> {
        // Find the ';' separator between params and data
        let semi_pos = raw_payload.iter().position(|&b| b == b';');

        let params_part = match semi_pos {
            Some(pos) => &raw_payload[..pos],
            None => raw_payload,
        };

        // Check if q= already exists in params
        let params_str = std::str::from_utf8(params_part).unwrap_or("");
        let has_quiet = params_str.split(',').any(|kv| kv.starts_with("q="));

        let mut result = Vec::with_capacity(raw_payload.len() + 4);

        if has_quiet {
            // Replace existing q=N with q=2
            for (i, kv) in params_str.split(',').enumerate() {
                if i > 0 {
                    result.push(b',');
                }
                if kv.starts_with("q=") {
                    result.extend_from_slice(b"q=2");
                } else {
                    result.extend_from_slice(kv.as_bytes());
                }
            }
        } else {
            // Append ,q=2 to params
            result.extend_from_slice(params_part);
            result.extend_from_slice(b",q=2");
        }

        // Append data portion if present
        if let Some(pos) = semi_pos {
            result.push(b';');
            result.extend_from_slice(&raw_payload[pos + 1..]);
        }

        result
    }

    fn handle_delete(&mut self, cmd: &KgpCommand, raw_payload: &[u8]) {
        // Forward delete to outer terminal
        self.forward_payload(raw_payload, 0, 0);

        let delete_type = cmd.params.delete.unwrap_or(b'a');
        match delete_type {
            b'a' | b'A' => {
                // 'a' = delete all visible placements, 'A' = delete all including data
                self.placements.clear();
                if delete_type == b'A' {
                    self.known_images.clear();
                    self.images.clear();
                }
            },
            b'i' | b'I' => {
                // 'i' = delete placements for image, 'I' = delete placements + data
                if let Some(image_id) = cmd.params.image_id {
                    self.placements.retain(|&(iid, _), _| iid != image_id);
                    if delete_type == b'I' {
                        self.known_images.remove(&image_id);
                        self.images.remove(&image_id);
                    }
                }
            },
            b'p' | b'P' => {
                // Delete by placement ID
                if let Some(pid) = cmd.params.placement_id {
                    let iid = cmd.params.image_id;
                    self.placements.retain(|&(img_id, plc_id), _| {
                        if plc_id != pid {
                            return true;
                        }
                        if let Some(target_iid) = iid {
                            img_id != target_iid
                        } else {
                            false
                        }
                    });
                }
            },
            _ => {},
        }
    }

    /// Handle a=q (query) command.
    ///
    /// Per the KGP spec, the terminal should "try to load the image and respond
    /// with either OK or an error, but it will not replace an existing image
    /// with the same id, nor will it store the image."
    ///
    /// This validates the payload (resolving file/shm references if needed) and
    /// responds with OK or an error. The image data is NOT stored.
    fn handle_query(&mut self, cmd: &KgpCommand) -> Option<Vec<u8>> {
        let medium = cmd.params.medium.unwrap_or(b'd');

        // For non-direct media, attempt to resolve the resource to validate it exists
        if medium != b'd' && !cmd.data.is_empty() {
            if Self::resolve_medium(cmd).is_none() {
                return Self::build_error_response(
                    &cmd.params,
                    "ENOENT:failed to resolve resource",
                );
            }
        }

        // For direct transfers, validate that the base64 data is decodable (if present)
        if medium == b'd' && !cmd.data.is_empty() {
            if base64::decode(&cmd.data).is_err() {
                return Self::build_error_response(&cmd.params, "EBADDATA:invalid base64 data");
            }
        }

        // Build response with proper ID handling
        // If image_number (I=) was specified, assign a new image_id and include both
        if cmd.params.image_number.is_some() && cmd.params.image_id.is_none() {
            let assigned_id = self.next_auto_image_id;
            self.next_auto_image_id += 1;
            let mut resp = Vec::new();
            resp.extend_from_slice(b"\x1b_G");
            resp.extend_from_slice(format!("i={}", assigned_id).as_bytes());
            if let Some(num) = cmd.params.image_number {
                resp.extend_from_slice(format!(",I={}", num).as_bytes());
            }
            resp.extend_from_slice(b";OK\x1b\\");
            return Some(resp);
        }

        Self::build_ok_response(&cmd.params)
    }

    /// Build an OK response: ESC_G i=<id>,p=<pid>;OK ESC\
    fn build_ok_response(params: &KgpParams) -> Option<Vec<u8>> {
        let mut resp = Vec::new();
        resp.extend_from_slice(b"\x1b_G");
        if let Some(id) = params.image_id {
            resp.extend_from_slice(format!("i={}", id).as_bytes());
        } else if let Some(num) = params.image_number {
            resp.extend_from_slice(format!("I={}", num).as_bytes());
        }
        if let Some(pid) = params.placement_id {
            resp.extend_from_slice(format!(",p={}", pid).as_bytes());
        }
        resp.extend_from_slice(b";OK\x1b\\");
        Some(resp)
    }

    /// Build an OK response with a specific image ID.
    fn build_ok_response_with_id(image_id: u32) -> Option<Vec<u8>> {
        let mut resp = Vec::new();
        resp.extend_from_slice(b"\x1b_G");
        resp.extend_from_slice(format!("i={}", image_id).as_bytes());
        resp.extend_from_slice(b";OK\x1b\\");
        Some(resp)
    }

    /// Build an error response: ESC_G i=<id>;error_msg ESC\
    fn build_error_response(params: &KgpParams, msg: &str) -> Option<Vec<u8>> {
        let mut resp = Vec::new();
        resp.extend_from_slice(b"\x1b_G");
        if let Some(id) = params.image_id {
            resp.extend_from_slice(format!("i={}", id).as_bytes());
        } else if let Some(num) = params.image_number {
            resp.extend_from_slice(format!("I={}", num).as_bytes());
        }
        resp.push(b';');
        resp.extend_from_slice(msg.as_bytes());
        resp.extend_from_slice(b"\x1b\\");
        Some(resp)
    }

    /// Resolve a non-direct transfer medium by reading the resource server-side
    /// and converting the command to direct (t=d) transfer.
    ///
    /// For t=f (file): reads the file at the base64-decoded path from `cmd.data`.
    /// For t=t (temp file): reads then deletes the file.
    /// For t=s (shared memory): reads POSIX shared memory (Unix only).
    ///
    /// Returns a new KgpCommand with the data replaced by base64-encoded file contents
    /// and medium set to direct, plus a new raw_payload for forwarding.
    /// Returns None if the resource cannot be resolved.
    fn resolve_medium(cmd: &KgpCommand) -> Option<(KgpCommand, Vec<u8>)> {
        let medium = cmd.params.medium.unwrap_or(b'd');
        if medium == b'd' {
            return None; // already direct, no resolution needed
        }

        // Decode the path/name from base64 payload
        let decoded = base64::decode(&cmd.data).ok()?;

        let image_bytes = match medium {
            b'f' | b't' => {
                // File or temp file: decoded bytes are a file path
                let path_str = std::str::from_utf8(&decoded).ok()?;
                let path = std::path::Path::new(path_str.trim());
                let data = std::fs::read(path).ok()?;
                // For temp files, delete after reading
                if medium == b't' {
                    let _ = std::fs::remove_file(path);
                }
                data
            },
            b's' => {
                // Shared memory: decoded bytes are the shm name
                #[cfg(unix)]
                {
                    Self::read_shared_memory(&decoded)?
                }
                #[cfg(not(unix))]
                {
                    return None;
                }
            },
            _ => return None,
        };

        // Re-encode the image data as base64
        let base64_data = base64::encode(&image_bytes);

        // Build new params with medium = direct
        let mut new_params = cmd.params.clone();
        new_params.medium = Some(b'd');

        // Build new raw_payload for forwarding: rebuild params string + base64 data
        let params_str = Self::rebuild_params_string(&new_params);
        let mut raw_payload = Vec::with_capacity(params_str.len() + 1 + base64_data.len());
        raw_payload.extend_from_slice(params_str.as_bytes());
        raw_payload.push(b';');
        raw_payload.extend_from_slice(base64_data.as_bytes());

        let new_cmd = KgpCommand {
            params: new_params,
            data: base64_data.into_bytes(),
        };

        Some((new_cmd, raw_payload))
    }

    /// Read POSIX shared memory by name.
    #[cfg(unix)]
    fn read_shared_memory(name_bytes: &[u8]) -> Option<Vec<u8>> {
        use std::os::unix::io::FromRawFd;

        let name_str = std::str::from_utf8(name_bytes).ok()?;
        let c_name = std::ffi::CString::new(name_str).ok()?;

        unsafe {
            let fd = libc::shm_open(c_name.as_ptr(), libc::O_RDONLY, 0);
            if fd < 0 {
                return None;
            }

            // Get the size
            let mut stat: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut stat) != 0 {
                libc::close(fd);
                return None;
            }
            let size = stat.st_size as usize;

            // Read the data
            let mut file = std::fs::File::from_raw_fd(fd);
            let mut buf = vec![0u8; size];
            use std::io::Read;
            if file.read_exact(&mut buf).is_err() {
                return None;
            }

            // Unlink the shared memory (KGP spec: consumer should unlink)
            libc::shm_unlink(c_name.as_ptr());

            Some(buf)
        }
    }

    /// Rebuild a KGP params string from KgpParams struct.
    fn rebuild_params_string(params: &KgpParams) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(a) = params.action {
            parts.push(format!("a={}", a as char));
        }
        if let Some(f) = params.format {
            parts.push(format!("f={}", f));
        }
        if let Some(t) = params.medium {
            parts.push(format!("t={}", t as char));
        }
        if let Some(s) = params.width {
            parts.push(format!("s={}", s));
        }
        if let Some(v) = params.height {
            parts.push(format!("v={}", v));
        }
        if let Some(i) = params.image_id {
            parts.push(format!("i={}", i));
        }
        if let Some(n) = params.image_number {
            parts.push(format!("I={}", n));
        }
        if let Some(p) = params.placement_id {
            parts.push(format!("p={}", p));
        }
        if let Some(m) = params.more {
            parts.push(format!("m={}", m));
        }
        if let Some(o) = params.compression {
            parts.push(format!("o={}", o as char));
        }
        if let Some(c) = params.columns {
            parts.push(format!("c={}", c));
        }
        if let Some(r) = params.rows {
            parts.push(format!("r={}", r));
        }
        if let Some(x) = params.x_offset {
            parts.push(format!("X={}", x));
        }
        if let Some(y) = params.y_offset {
            parts.push(format!("Y={}", y));
        }
        if let Some(q) = params.quiet {
            parts.push(format!("q={}", q));
        }
        if let Some(c) = params.cursor_movement {
            parts.push(format!("C={}", c));
        }
        if let Some(d) = params.delete {
            parts.push(format!("d={}", d as char));
        }
        if let Some(u) = params.unicode_placeholder {
            parts.push(format!("U={}", u));
        }
        if let Some(z) = params.z_index {
            parts.push(format!("z={}", z));
        }
        parts.join(",")
    }

    /// Drain pending forward chunks for rendering.
    /// In Passthrough mode, returns queued chunks directly.
    /// In ProxyTranslate mode, also generates viewport-aware placement diff chunks.
    pub fn drain_forward_chunks(
        &mut self,
        scrollback_offset: usize,
        viewport_height: usize,
        x_offset: usize,
        y_offset: usize,
    ) -> Vec<KittyImageChunk> {
        // Always drain any pending forward chunks first (from handle_command)
        let mut chunks = std::mem::take(&mut self.pending_forward);

        // Apply pane screen coordinate offsets to Passthrough chunks
        // (ProxyTranslate chunks from generate_viewport_diff already have offsets applied)
        for chunk in &mut chunks {
            chunk.cell_y = chunk.cell_y.saturating_sub(scrollback_offset) + y_offset;
            chunk.cell_x = chunk.cell_x + x_offset;
        }

        if self.mode == KgpMode::ProxyTranslate {
            // Generate diff-based viewport chunks
            let viewport_chunks =
                self.generate_viewport_diff(scrollback_offset, viewport_height, x_offset, y_offset);
            chunks.extend(viewport_chunks);
        }

        chunks
    }

    /// Generate diff-based chunks for the current viewport.
    /// Compares current visible placements against what the outer terminal shows,
    /// emitting delete commands for removed placements and transfer+display for new ones.
    fn generate_viewport_diff(
        &mut self,
        scrollback_offset: usize,
        viewport_height: usize,
        x_offset: usize,
        y_offset: usize,
    ) -> Vec<KittyImageChunk> {
        let mut chunks = Vec::new();

        // Determine which placements are currently visible
        let viewport_top = scrollback_offset;
        let viewport_bottom = scrollback_offset + viewport_height;
        let mut currently_visible: HashMap<(u32, u32), (usize, usize)> = HashMap::new();

        for (&key, placement) in &self.placements {
            let abs_y = placement.cell_y_from_scrollback_top;
            if abs_y >= viewport_top && abs_y < viewport_bottom {
                let viewport_y = abs_y - viewport_top + y_offset;
                let viewport_x = placement.cell_x + x_offset;
                currently_visible.insert(key, (viewport_x, viewport_y));
            }
        }

        // 1. Delete placements that are no longer visible
        let prev_keys: Vec<(u32, u32)> =
            self.outer_state.active_placements.keys().cloned().collect();
        for key in &prev_keys {
            if !currently_visible.contains_key(key) {
                // Emit delete command for this placement
                let (image_id, placement_id) = *key;
                let delete_payload = format!("a=d,d=i,i={},p={},q=2", image_id, placement_id);
                chunks.push(KittyImageChunk {
                    cell_x: 0,
                    cell_y: 0,
                    image_id,
                    apc_payload: delete_payload.into_bytes(),
                });
                self.outer_state.active_placements.remove(key);
            }
        }

        // 2. Add or re-position placements that are now visible
        for (&key, &(vx, vy)) in &currently_visible {
            let (image_id, placement_id) = key;
            let prev_pos = self.outer_state.active_placements.get(&key);

            if prev_pos == Some(&(vx, vy)) {
                // Same position, no change needed
                continue;
            }

            // If position changed, delete old first
            if prev_pos.is_some() {
                let delete_payload = format!("a=d,d=i,i={},p={},q=2", image_id, placement_id);
                chunks.push(KittyImageChunk {
                    cell_x: 0,
                    cell_y: 0,
                    image_id,
                    apc_payload: delete_payload.into_bytes(),
                });
            }

            // Check if image data needs to be transmitted
            if !self.outer_state.transmitted_images.contains(&image_id) {
                if let Some(image) = self.images.get(&image_id) {
                    // Transmit image data first (a=t, not display)
                    let mut params_str = format!("a=t,i={},q=2,f={}", image_id, image.format);
                    if image.pixel_width > 0 {
                        params_str.push_str(&format!(",s={}", image.pixel_width));
                    }
                    if image.pixel_height > 0 {
                        params_str.push_str(&format!(",v={}", image.pixel_height));
                    }

                    // Chunk the data
                    const CHUNK_SIZE: usize = 4096;
                    if image.raw_base64.len() <= CHUNK_SIZE {
                        let mut payload =
                            Vec::with_capacity(params_str.len() + 1 + image.raw_base64.len());
                        payload.extend_from_slice(params_str.as_bytes());
                        if !image.raw_base64.is_empty() {
                            payload.push(b';');
                            payload.extend_from_slice(&image.raw_base64);
                        }
                        chunks.push(KittyImageChunk {
                            cell_x: vx,
                            cell_y: vy,
                            image_id,
                            apc_payload: payload,
                        });
                    } else {
                        let data_chunks: Vec<&[u8]> = image.raw_base64.chunks(CHUNK_SIZE).collect();
                        for (idx, chunk) in data_chunks.iter().enumerate() {
                            let is_last = idx == data_chunks.len() - 1;
                            let m = if is_last { 0 } else { 1 };
                            let cp = if idx == 0 {
                                format!("{},m={}", params_str, m)
                            } else {
                                format!("m={},q=2", m)
                            };
                            let mut payload = Vec::with_capacity(cp.len() + 1 + chunk.len());
                            payload.extend_from_slice(cp.as_bytes());
                            payload.push(b';');
                            payload.extend_from_slice(chunk);
                            chunks.push(KittyImageChunk {
                                cell_x: vx,
                                cell_y: vy,
                                image_id,
                                apc_payload: payload,
                            });
                        }
                    }
                    self.outer_state.transmitted_images.insert(image_id);
                }
            }

            // Place the image at the viewport position (a=p)
            let placement = self.placements.get(&key);
            let mut place_str = format!("a=p,i={},p={},q=2", image_id, placement_id);
            if let Some(p) = placement {
                if let Some(c) = p.columns {
                    place_str.push_str(&format!(",c={}", c));
                }
                if let Some(r) = p.rows {
                    place_str.push_str(&format!(",r={}", r));
                }
                if p.z_index != 0 {
                    place_str.push_str(&format!(",z={}", p.z_index));
                }
            }
            chunks.push(KittyImageChunk {
                cell_x: vx,
                cell_y: vy,
                image_id,
                apc_payload: place_str.into_bytes(),
            });

            // Update outer state
            self.outer_state.active_placements.insert(key, (vx, vy));
        }

        chunks
    }

    /// Mark all known images as needing re-display (e.g., after resize or scroll).
    pub fn mark_all_changed(&mut self) {
        // Clear outer state to force re-emission of all visible placements
        self.outer_state.active_placements.clear();
    }

    pub fn clear(&mut self) {
        self.known_images.clear();
        self.images.clear();
        self.placements.clear();
        self.pending_transfer_id = None;
        self.pending_transfer_base64.clear();
        self.pending_transfer_params = None;
        self.pending_forward.clear();
        self.outer_state = OuterTerminalState::default();
    }

    /// Queue a delete-all command to be forwarded to the outer terminal.
    /// Used when leaving alternate screen or closing a pane.
    pub fn queue_delete_all(&mut self) {
        self.clear();
        self.pending_forward.push(KittyImageChunk {
            cell_x: 0,
            cell_y: 0,
            image_id: 0,
            apc_payload: b"a=d,d=A,q=2".to_vec(),
        });
    }

    /// Get the number of stored images (for diagnostics/testing).
    pub fn stored_image_count(&self) -> usize {
        self.images.len()
    }

    /// Get the number of active placements (for diagnostics/testing).
    pub fn placement_count(&self) -> usize {
        self.placements.len()
    }
}

// ─── KittyImageChunk ─────────────────────────────────────────────────────────

/// A KGP image chunk ready for rendering, analogous to SixelImageChunk.
#[derive(Debug, Clone)]
pub struct KittyImageChunk {
    /// Cell X coordinate (with pane offset applied)
    pub cell_x: usize,
    /// Cell Y coordinate (with pane offset applied)
    pub cell_y: usize,
    /// Image ID for reference
    pub image_id: u32,
    /// Full APC payload (without ESC _ G prefix and ESC \ suffix)
    pub apc_payload: Vec<u8>,
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn collect_passthrough(events: &[ApcScanEvent]) -> Vec<u8> {
        let mut result = Vec::new();
        for event in events {
            if let ApcScanEvent::Passthrough(bytes) = event {
                result.extend_from_slice(bytes);
            }
        }
        result
    }

    fn collect_payloads(events: &[ApcScanEvent]) -> Vec<Vec<u8>> {
        events
            .iter()
            .filter_map(|e| {
                if let ApcScanEvent::KittyPayload(payload) = e {
                    Some(payload.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    #[test]
    fn test_apc_prescanner_basic() {
        let mut scanner = ApcPreScanner::new();
        // ESC _ G a=T,f=100;AAAA ESC \
        let input = b"\x1b_Ga=T,f=100;AAAA\x1b\\";
        let events = scanner.scan(input);
        assert!(collect_passthrough(&events).is_empty());
        let payloads = collect_payloads(&events);
        assert_eq!(payloads.len(), 1);
        assert_eq!(payloads[0], b"a=T,f=100;AAAA");
    }

    #[test]
    fn test_apc_prescanner_mixed() {
        let mut scanner = ApcPreScanner::new();
        // Normal text, then KGP, then more text
        let input = b"hello\x1b_Ga=T;data\x1b\\world";
        let events = scanner.scan(input);
        // Events should be interleaved: Passthrough("hello"), KittyPayload, Passthrough("world")
        assert_eq!(events.len(), 3);
        match &events[0] {
            ApcScanEvent::Passthrough(b) => assert_eq!(b, b"hello"),
            _ => panic!("expected Passthrough"),
        }
        match &events[1] {
            ApcScanEvent::KittyPayload(p) => assert_eq!(p, b"a=T;data"),
            _ => panic!("expected KittyPayload"),
        }
        match &events[2] {
            ApcScanEvent::Passthrough(b) => assert_eq!(b, b"world"),
            _ => panic!("expected Passthrough"),
        }
    }

    #[test]
    fn test_apc_prescanner_non_kgp_apc() {
        let mut scanner = ApcPreScanner::new();
        // Non-KGP APC (doesn't start with G)
        let input = b"\x1b_Xsomething\x1b\\";
        let events = scanner.scan(input);
        assert!(collect_passthrough(&events).is_empty());
        assert!(collect_payloads(&events).is_empty());
    }

    #[test]
    fn test_apc_prescanner_pass_normal_esc() {
        let mut scanner = ApcPreScanner::new();
        // ESC [ 1 m (CSI bold) should pass through
        let input = b"\x1b[1m";
        let events = scanner.scan(input);
        assert_eq!(collect_passthrough(&events), b"\x1b[1m");
        assert!(collect_payloads(&events).is_empty());
    }

    #[test]
    fn test_kgp_parse_payload() {
        let payload = b"a=T,f=100,s=800,v=600,i=42;SGVsbG8=";
        let cmd = parse_kgp_payload(payload);
        assert_eq!(cmd.params.action, Some(b'T'));
        assert_eq!(cmd.params.format, Some(100));
        assert_eq!(cmd.params.width, Some(800));
        assert_eq!(cmd.params.height, Some(600));
        assert_eq!(cmd.params.image_id, Some(42));
        assert_eq!(cmd.data, b"SGVsbG8=");
    }

    #[test]
    fn test_kgp_parse_no_data() {
        let payload = b"a=d,d=a,i=5";
        let cmd = parse_kgp_payload(payload);
        assert_eq!(cmd.params.action, Some(b'd'));
        assert_eq!(cmd.params.delete, Some(b'a'));
        assert_eq!(cmd.params.image_id, Some(5));
        assert!(cmd.data.is_empty());
    }

    #[test]
    fn test_passthrough_forward_all_chunks() {
        let mut grid = KittyImageGrid::new();

        // Intermediate chunk (m=1) should now be forwarded
        let raw1 = b"a=T,f=100,i=1,m=1;AAAA";
        let cmd1 = parse_kgp_payload(raw1);
        let resp1 = grid.handle_command(cmd1, raw1, 5, 10);
        assert!(resp1.is_none()); // intermediate chunk gets no response
        let chunks1 = grid.drain_forward_chunks(0, 24, 0, 0);
        assert_eq!(chunks1.len(), 1); // intermediate chunk IS forwarded
        let payload_str1 = std::str::from_utf8(&chunks1[0].apc_payload).unwrap();
        assert!(payload_str1.contains("q=2"));
        assert!(payload_str1.contains("AAAA"));

        // Final chunk (m=0) should also be forwarded + get response
        let raw2 = b"m=0;BBBB";
        let cmd2 = parse_kgp_payload(raw2);
        let resp2 = grid.handle_command(cmd2, raw2, 5, 10);
        assert!(resp2.is_some()); // final chunk gets response
        let chunks2 = grid.drain_forward_chunks(0, 24, 0, 0);
        assert_eq!(chunks2.len(), 1);
        let payload_str2 = std::str::from_utf8(&chunks2[0].apc_payload).unwrap();
        assert!(payload_str2.contains("q=2"));
        assert!(payload_str2.contains("BBBB"));
    }

    #[test]
    fn test_passthrough_final_chunk_response() {
        let mut grid = KittyImageGrid::new();

        // First chunk (m=1) - now forwarded
        let raw1 = b"a=T,f=100,i=1,m=1;AAAA";
        let cmd1 = parse_kgp_payload(raw1);
        let resp1 = grid.handle_command(cmd1, raw1, 0, 0);
        assert!(resp1.is_none()); // no response for intermediate

        // Final chunk (m=0) - should get response
        let raw2 = b"m=0;BBBB";
        let cmd2 = parse_kgp_payload(raw2);
        let resp2 = grid.handle_command(cmd2, raw2, 0, 0);
        assert!(resp2.is_some());
        let resp_bytes = resp2.unwrap();
        let resp_str = std::str::from_utf8(&resp_bytes).unwrap();
        assert!(resp_str.contains("i=1"));
        assert!(resp_str.contains("OK"));
    }

    #[test]
    fn test_add_quiet_to_payload() {
        // No existing q=
        let payload = b"a=T,f=100;data";
        let result = KittyImageGrid::add_quiet_to_payload(payload);
        assert_eq!(std::str::from_utf8(&result).unwrap(), "a=T,f=100,q=2;data");

        // Existing q=0
        let payload2 = b"a=T,q=0;data";
        let result2 = KittyImageGrid::add_quiet_to_payload(payload2);
        assert_eq!(std::str::from_utf8(&result2).unwrap(), "a=T,q=2;data");

        // No data portion
        let payload3 = b"a=d,d=A";
        let result3 = KittyImageGrid::add_quiet_to_payload(payload3);
        assert_eq!(std::str::from_utf8(&result3).unwrap(), "a=d,d=A,q=2");
    }

    #[test]
    fn test_delete_forwarding() {
        let mut grid = KittyImageGrid::new();
        let raw = b"a=d,d=A";
        let cmd = parse_kgp_payload(raw);
        let resp = grid.handle_command(cmd, raw, 0, 0);
        assert!(resp.is_none());
        let chunks = grid.drain_forward_chunks(0, 24, 0, 0);
        assert_eq!(chunks.len(), 1);
        let payload_str = std::str::from_utf8(&chunks[0].apc_payload).unwrap();
        assert!(payload_str.contains("a=d"));
        assert!(payload_str.contains("q=2"));
    }

    // ── ProxyTranslate mode tests ───────────────────────────────────────────

    #[test]
    fn test_proxy_single_chunk_transmit_display() {
        let mut grid = KittyImageGrid::new();
        grid.set_mode(KgpMode::ProxyTranslate);

        let raw = b"a=T,f=100,i=10,s=100,v=50;AQID";
        let cmd = parse_kgp_payload(raw);
        let resp = grid.handle_command(cmd, raw, 3, 7);
        // Should get OK response
        assert!(resp.is_some());
        let resp_bytes = resp.unwrap();
        let resp_str = std::str::from_utf8(&resp_bytes).unwrap();
        assert!(resp_str.contains("i=10"));
        assert!(resp_str.contains("OK"));

        // Image should be stored
        assert_eq!(grid.stored_image_count(), 1);
        // Placement should be created (a=T)
        assert_eq!(grid.placement_count(), 1);

        // Viewport diff should emit transmit + place chunks
        let chunks = grid.drain_forward_chunks(0, 24, 0, 0);
        assert!(!chunks.is_empty());
        let all_payload: String = chunks
            .iter()
            .map(|c| std::str::from_utf8(&c.apc_payload).unwrap())
            .collect::<Vec<_>>()
            .join("|");
        assert!(all_payload.contains("i=10"));
        assert!(all_payload.contains("q=2"));
        assert!(all_payload.contains("AQID"));
    }

    #[test]
    fn test_proxy_multi_chunk_accumulation() {
        let mut grid = KittyImageGrid::new();
        grid.set_mode(KgpMode::ProxyTranslate);

        // Chunk 1 (intermediate)
        let raw1 = b"a=T,f=100,i=20,s=200,v=100,m=1;AAAA";
        let cmd1 = parse_kgp_payload(raw1);
        let resp1 = grid.handle_command(cmd1, raw1, 0, 0);
        assert!(resp1.is_none()); // no response for intermediate
        assert_eq!(grid.stored_image_count(), 0); // not yet stored

        // Chunk 2 (intermediate)
        let raw2 = b"m=1;BBBB";
        let cmd2 = parse_kgp_payload(raw2);
        let resp2 = grid.handle_command(cmd2, raw2, 0, 0);
        assert!(resp2.is_none());

        // Chunk 3 (final)
        let raw3 = b"m=0;CCCC";
        let cmd3 = parse_kgp_payload(raw3);
        let resp3 = grid.handle_command(cmd3, raw3, 5, 15);
        assert!(resp3.is_some()); // OK response for final
        let resp3_bytes = resp3.unwrap();
        let resp_str = std::str::from_utf8(&resp3_bytes).unwrap();
        assert!(resp_str.contains("i=20"));

        // Image stored with all accumulated data
        assert_eq!(grid.stored_image_count(), 1);
        assert_eq!(grid.placement_count(), 1);

        // Check forwarded chunks contain accumulated data
        let chunks = grid.drain_forward_chunks(0, 24, 0, 0);
        assert!(!chunks.is_empty());
        // All base64 data should be present (AAAA + BBBB + CCCC = 12 bytes, fits in one chunk)
        let all_payload: String = chunks
            .iter()
            .map(|c| std::str::from_utf8(&c.apc_payload).unwrap())
            .collect::<Vec<_>>()
            .join("|");
        assert!(all_payload.contains("AAAA"));
        assert!(all_payload.contains("BBBB"));
        assert!(all_payload.contains("CCCC"));
    }

    #[test]
    fn test_proxy_transmit_only_no_placement() {
        let mut grid = KittyImageGrid::new();
        grid.set_mode(KgpMode::ProxyTranslate);

        // a=t (transmit only, no display)
        let raw = b"a=t,f=100,i=30;DATA";
        let cmd = parse_kgp_payload(raw);
        let resp = grid.handle_command(cmd, raw, 0, 0);
        assert!(resp.is_some());

        // Image stored but no placement
        assert_eq!(grid.stored_image_count(), 1);
        assert_eq!(grid.placement_count(), 0);
    }

    #[test]
    fn test_proxy_display_existing_image() {
        let mut grid = KittyImageGrid::new();
        grid.set_mode(KgpMode::ProxyTranslate);

        // First, transmit an image (a=t) at row 0
        let raw_t = b"a=t,f=100,i=40;IMAGEDATA";
        let cmd_t = parse_kgp_payload(raw_t);
        grid.handle_command(cmd_t, raw_t, 0, 0);
        assert_eq!(grid.stored_image_count(), 1);
        assert_eq!(grid.placement_count(), 0);

        // Then display it (a=p) at row 8
        let raw_p = b"a=p,i=40,c=10,r=5";
        let cmd_p = parse_kgp_payload(raw_p);
        let resp = grid.handle_command(cmd_p, raw_p, 2, 8);
        // Display (a=p) returns an OK response when quiet < 1
        assert!(resp.is_some());
        let resp_bytes = resp.unwrap();
        let resp_str = std::str::from_utf8(&resp_bytes).unwrap();
        assert!(resp_str.contains("i=40"));
        assert!(resp_str.contains("OK"));

        assert_eq!(grid.placement_count(), 1);
        // Viewport diff will emit transmit + place
        let chunks = grid.drain_forward_chunks(0, 24, 0, 0);
        let has_place = chunks.iter().any(|c| {
            let s = std::str::from_utf8(&c.apc_payload).unwrap_or("");
            s.contains("a=p") && s.contains("i=40") && s.contains("q=2")
        });
        assert!(has_place, "Should emit a=p for displayed image");
    }

    #[test]
    fn test_proxy_delete_by_image_id() {
        let mut grid = KittyImageGrid::new();
        grid.set_mode(KgpMode::ProxyTranslate);

        // Transmit + display
        let raw = b"a=T,f=100,i=50;DATA";
        let cmd = parse_kgp_payload(raw);
        grid.handle_command(cmd, raw, 0, 0);
        assert_eq!(grid.stored_image_count(), 1);
        assert_eq!(grid.placement_count(), 1);
        grid.drain_forward_chunks(0, 24, 0, 0);

        // Delete by image ID (d=I removes data + placements)
        let raw_d = b"a=d,d=I,i=50";
        let cmd_d = parse_kgp_payload(raw_d);
        grid.handle_command(cmd_d, raw_d, 0, 0);
        assert_eq!(grid.stored_image_count(), 0);
        assert_eq!(grid.placement_count(), 0);
    }

    #[test]
    fn test_proxy_delete_all() {
        let mut grid = KittyImageGrid::new();
        grid.set_mode(KgpMode::ProxyTranslate);

        // Add two images
        let raw1 = b"a=T,f=100,i=60;DATA1";
        let cmd1 = parse_kgp_payload(raw1);
        grid.handle_command(cmd1, raw1, 0, 0);
        let raw2 = b"a=T,f=100,i=61;DATA2";
        let cmd2 = parse_kgp_payload(raw2);
        grid.handle_command(cmd2, raw2, 0, 0);
        assert_eq!(grid.stored_image_count(), 2);
        assert_eq!(grid.placement_count(), 2);
        grid.drain_forward_chunks(0, 24, 0, 0);

        // Delete all (d=A)
        let raw_d = b"a=d,d=A";
        let cmd_d = parse_kgp_payload(raw_d);
        grid.handle_command(cmd_d, raw_d, 0, 0);
        assert_eq!(grid.stored_image_count(), 0);
        assert_eq!(grid.placement_count(), 0);
    }

    // ── Scroll synchronization tests ────────────────────────────────────────

    #[test]
    fn test_viewport_diff_shows_visible_placements() {
        let mut grid = KittyImageGrid::new();
        grid.set_mode(KgpMode::ProxyTranslate);

        // Place image at scrollback row 5 (absolute)
        let raw = b"a=T,f=100,i=70;IMGDATA";
        let cmd = parse_kgp_payload(raw);
        grid.handle_command(cmd, raw, 2, 5);

        // First drain: viewport [0..24], image at row 5 should be visible
        let chunks = grid.drain_forward_chunks(0, 24, 0, 0);
        let has_place = chunks.iter().any(|c| {
            let s = std::str::from_utf8(&c.apc_payload).unwrap_or("");
            s.contains("a=p") && s.contains("i=70")
        });
        assert!(has_place, "Should emit a=p for visible placement");
    }

    #[test]
    fn test_viewport_diff_hides_scrolled_out_placements() {
        let mut grid = KittyImageGrid::new();
        grid.set_mode(KgpMode::ProxyTranslate);

        // Place image at scrollback row 5
        let raw = b"a=T,f=100,i=71;IMGDATA";
        let cmd = parse_kgp_payload(raw);
        grid.handle_command(cmd, raw, 0, 5);

        // First render: viewport [0..24], image at row 5 is visible
        let chunks1 = grid.drain_forward_chunks(0, 24, 0, 0);
        assert!(!chunks1.is_empty(), "Image should appear in viewport");

        // Scroll down: viewport [10..34], image at row 5 is now ABOVE viewport
        let chunks2 = grid.drain_forward_chunks(10, 24, 0, 0);
        // Should have a delete command for the placement
        let has_delete = chunks2.iter().any(|c| {
            let s = std::str::from_utf8(&c.apc_payload).unwrap_or("");
            s.contains("a=d") && s.contains("i=71")
        });
        assert!(has_delete, "Should emit delete for scrolled-out placement");
    }

    #[test]
    fn test_viewport_diff_no_change_same_viewport() {
        let mut grid = KittyImageGrid::new();
        grid.set_mode(KgpMode::ProxyTranslate);

        // Place image at scrollback row 3
        let raw = b"a=T,f=100,i=72;DATA";
        let cmd = parse_kgp_payload(raw);
        grid.handle_command(cmd, raw, 1, 3);
        grid.drain_forward_chunks(0, 24, 0, 0);

        // First render at viewport [0..24]
        let _chunks1 = grid.drain_forward_chunks(0, 24, 0, 0);

        // Second render at same viewport - no changes should be emitted
        let chunks2 = grid.drain_forward_chunks(0, 24, 0, 0);
        assert!(
            chunks2.is_empty(),
            "No changes when viewport hasn't changed"
        );
    }

    #[test]
    fn test_viewport_diff_reappears_on_scroll_back() {
        let mut grid = KittyImageGrid::new();
        grid.set_mode(KgpMode::ProxyTranslate);

        // Place image at scrollback row 5
        let raw = b"a=T,f=100,i=73;DATA";
        let cmd = parse_kgp_payload(raw);
        grid.handle_command(cmd, raw, 0, 5);
        grid.drain_forward_chunks(0, 24, 0, 0);

        // Render 1: visible
        let _c1 = grid.drain_forward_chunks(0, 24, 0, 0);

        // Render 2: scroll past it
        let _c2 = grid.drain_forward_chunks(10, 24, 0, 0);

        // Render 3: scroll back - should reappear with a=p (data already transmitted)
        let c3 = grid.drain_forward_chunks(0, 24, 0, 0);
        let has_place = c3.iter().any(|c| {
            let s = std::str::from_utf8(&c.apc_payload).unwrap_or("");
            s.contains("a=p") && s.contains("i=73")
        });
        assert!(
            has_place,
            "Image should reappear when scrolled back into view"
        );

        // Should NOT re-transmit data (already transmitted)
        let has_transmit = c3.iter().any(|c| {
            let s = std::str::from_utf8(&c.apc_payload).unwrap_or("");
            s.contains("a=t") && s.contains("i=73")
        });
        assert!(
            !has_transmit,
            "Should not re-transmit already sent image data"
        );
    }

    // ── Floating pane occlusion tests ─────────────────────────────────────

    #[test]
    fn test_occlusion_chunk_covered_by_floating_pane() {
        use crate::output::FloatingPanesStack;
        use zellij_utils::pane_size::{Dimension, PaneGeom};

        let mut stack = FloatingPanesStack::default();
        stack.layers.push(PaneGeom {
            x: 5,
            y: 5,
            cols: Dimension::fixed(20),
            rows: Dimension::fixed(10),
            ..Default::default()
        });

        let chunks = vec![KittyImageChunk {
            cell_x: 10,
            cell_y: 8,
            image_id: 1,
            apc_payload: b"a=p,i=1,q=2".to_vec(),
        }];

        let result = stack.visible_kitty_image_chunks(chunks, None);
        assert!(
            result.is_empty(),
            "Chunk inside floating pane should be hidden"
        );
    }

    #[test]
    fn test_occlusion_chunk_not_covered() {
        use crate::output::FloatingPanesStack;
        use zellij_utils::pane_size::{Dimension, PaneGeom};

        let mut stack = FloatingPanesStack::default();
        stack.layers.push(PaneGeom {
            x: 5,
            y: 5,
            cols: Dimension::fixed(20),
            rows: Dimension::fixed(10),
            ..Default::default()
        });

        let chunks = vec![KittyImageChunk {
            cell_x: 2,
            cell_y: 2,
            image_id: 1,
            apc_payload: b"a=p,i=1,q=2".to_vec(),
        }];

        let result = stack.visible_kitty_image_chunks(chunks, None);
        assert_eq!(
            result.len(),
            1,
            "Chunk outside floating pane should remain visible"
        );
    }

    #[test]
    fn test_occlusion_z_index_skips_lower_layers() {
        use crate::output::FloatingPanesStack;
        use zellij_utils::pane_size::{Dimension, PaneGeom};

        let mut stack = FloatingPanesStack::default();
        // Layer 0 (below our z_index)
        stack.layers.push(PaneGeom {
            x: 0,
            y: 0,
            cols: Dimension::fixed(80),
            rows: Dimension::fixed(24),
            ..Default::default()
        });
        // Layer 1 (at our z_index - should be checked)
        stack.layers.push(PaneGeom {
            x: 10,
            y: 10,
            cols: Dimension::fixed(5),
            rows: Dimension::fixed(5),
            ..Default::default()
        });

        let chunks = vec![KittyImageChunk {
            cell_x: 5,
            cell_y: 5,
            image_id: 1,
            apc_payload: b"a=p,i=1,q=2".to_vec(),
        }];

        // z_index=1 means skip layer 0, only check layer 1
        let result = stack.visible_kitty_image_chunks(chunks, Some(1));
        assert_eq!(
            result.len(),
            1,
            "Chunk should be visible because layer 0 is skipped"
        );
    }

    // ── Resource resolution tests ─────────────────────────────────────────

    #[test]
    fn test_resolve_file_transfer() {
        use std::io::Write;

        let mut grid = KittyImageGrid::new();

        // Create a temp file with known content
        let dir = std::env::temp_dir();
        let file_path = dir.join("zellij_kgp_test_resolve.png");
        let image_data = b"FAKE_PNG_DATA";
        {
            let mut f = std::fs::File::create(&file_path).unwrap();
            f.write_all(image_data).unwrap();
        }

        // Encode the file path as base64 (this is what KGP apps send for t=f)
        let path_b64 = base64::encode(file_path.to_str().unwrap().as_bytes());
        let raw = format!("a=T,f=100,i=100,t=f;{}", path_b64);
        let raw_bytes = raw.as_bytes();
        let cmd = parse_kgp_payload(raw_bytes);

        let resp = grid.handle_command(cmd, raw_bytes, 0, 0);
        // Should get OK response (not ENOENT error)
        assert!(resp.is_some());
        let resp_bytes = resp.unwrap();
        let resp_str = std::str::from_utf8(&resp_bytes).unwrap();
        assert!(resp_str.contains("OK"), "Expected OK, got: {}", resp_str);

        // Clean up
        let _ = std::fs::remove_file(&file_path);
    }

    #[test]
    fn test_resolve_temp_file_deleted_after_read() {
        use std::io::Write;

        let mut grid = KittyImageGrid::new();

        let dir = std::env::temp_dir();
        let file_path = dir.join("zellij_kgp_test_temp.png");
        let image_data = b"TEMP_IMG";
        {
            let mut f = std::fs::File::create(&file_path).unwrap();
            f.write_all(image_data).unwrap();
        }

        let path_b64 = base64::encode(file_path.to_str().unwrap().as_bytes());
        let raw = format!("a=T,f=100,i=101,t=t;{}", path_b64);
        let raw_bytes = raw.as_bytes();
        let cmd = parse_kgp_payload(raw_bytes);

        let resp = grid.handle_command(cmd, raw_bytes, 0, 0);
        assert!(resp.is_some());
        let resp_bytes = resp.unwrap();
        let resp_str = std::str::from_utf8(&resp_bytes).unwrap();
        assert!(resp_str.contains("OK"), "Expected OK, got: {}", resp_str);

        // Temp file should be deleted
        assert!(
            !file_path.exists(),
            "Temp file should be deleted after t=t transfer"
        );
    }

    #[test]
    fn test_resolve_nonexistent_file_returns_error() {
        let mut grid = KittyImageGrid::new();

        let path_b64 = base64::encode(b"/nonexistent/path/image.png");
        let raw = format!("a=T,f=100,i=102,t=f;{}", path_b64);
        let raw_bytes = raw.as_bytes();
        let cmd = parse_kgp_payload(raw_bytes);

        let resp = grid.handle_command(cmd, raw_bytes, 0, 0);
        assert!(resp.is_some());
        let resp_bytes = resp.unwrap();
        let resp_str = std::str::from_utf8(&resp_bytes).unwrap();
        assert!(
            resp_str.contains("ENOENT"),
            "Expected ENOENT error, got: {}",
            resp_str
        );
    }

    #[test]
    fn test_resolve_file_passthrough_mode() {
        use std::io::Write;

        let mut grid = KittyImageGrid::new();
        // Passthrough mode (default)

        let dir = std::env::temp_dir();
        let file_path = dir.join("zellij_kgp_test_pt_resolve.png");
        let image_data = b"PT_IMG_DATA";
        {
            let mut f = std::fs::File::create(&file_path).unwrap();
            f.write_all(image_data).unwrap();
        }

        let path_b64 = base64::encode(file_path.to_str().unwrap().as_bytes());
        let raw = format!("a=T,f=100,i=103,t=f;{}", path_b64);
        let raw_bytes = raw.as_bytes();
        let cmd = parse_kgp_payload(raw_bytes);

        let resp = grid.handle_command(cmd, raw_bytes, 0, 0);
        assert!(resp.is_some());
        let resp_bytes = resp.unwrap();
        let resp_str = std::str::from_utf8(&resp_bytes).unwrap();
        assert!(
            resp_str.contains("OK"),
            "Passthrough mode should also resolve file: {}",
            resp_str
        );

        // Should have forwarded chunks with resolved base64 data (not the file path)
        let chunks = grid.drain_forward_chunks(0, 24, 0, 0);
        assert!(!chunks.is_empty());
        let payload_str = std::str::from_utf8(&chunks[0].apc_payload).unwrap();
        // The forwarded payload should contain t=d (converted from t=f)
        assert!(
            payload_str.contains("t=d"),
            "Forward payload should be t=d: {}",
            payload_str
        );

        let _ = std::fs::remove_file(&file_path);
    }

    // ── Query response tests ──────────────────────────────────────────────

    #[test]
    fn test_query_basic_ok_response() {
        let mut grid = KittyImageGrid::new();

        // Standard KGP detection query: a=q with minimal 1x1 pixel
        let raw = b"a=q,t=d,f=24,s=1,v=1,i=31;AAAA";
        let cmd = parse_kgp_payload(raw);
        let resp = grid.handle_command(cmd, raw, 0, 0);
        assert!(resp.is_some());
        let resp_bytes = resp.unwrap();
        let resp_str = std::str::from_utf8(&resp_bytes).unwrap();
        assert!(
            resp_str.contains("i=31"),
            "Response should echo image id: {}",
            resp_str
        );
        assert!(
            resp_str.contains("OK"),
            "Response should be OK: {}",
            resp_str
        );

        // Query should NOT store the image
        assert_eq!(
            grid.stored_image_count(),
            0,
            "Query should not store images"
        );
        assert_eq!(
            grid.placement_count(),
            0,
            "Query should not create placements"
        );
    }

    #[test]
    fn test_query_with_image_number() {
        let mut grid = KittyImageGrid::new();

        // Query using I= (image number) instead of i= (image id)
        let raw = b"a=q,t=d,f=24,s=1,v=1,I=42;AAAA";
        let cmd = parse_kgp_payload(raw);
        let resp = grid.handle_command(cmd, raw, 0, 0);
        assert!(resp.is_some());
        let resp_bytes = resp.unwrap();
        let resp_str = std::str::from_utf8(&resp_bytes).unwrap();
        // Should assign a new image id and include both i= and I=
        assert!(
            resp_str.contains("i="),
            "Response should include assigned i=: {}",
            resp_str
        );
        assert!(
            resp_str.contains("I=42"),
            "Response should echo I=42: {}",
            resp_str
        );
        assert!(
            resp_str.contains("OK"),
            "Response should be OK: {}",
            resp_str
        );
    }

    #[test]
    fn test_query_invalid_base64_returns_error() {
        let mut grid = KittyImageGrid::new();

        // Invalid base64 data
        let raw = b"a=q,t=d,f=24,s=1,v=1,i=99;!!!INVALID!!!";
        let cmd = parse_kgp_payload(raw);
        let resp = grid.handle_command(cmd, raw, 0, 0);
        assert!(resp.is_some());
        let resp_bytes = resp.unwrap();
        let resp_str = std::str::from_utf8(&resp_bytes).unwrap();
        assert!(
            resp_str.contains("EBADDATA"),
            "Should return EBADDATA: {}",
            resp_str
        );
    }

    #[test]
    fn test_query_file_validates_existence() {
        let mut grid = KittyImageGrid::new();

        // Query with t=f pointing to nonexistent file
        let path_b64 = base64::encode(b"/nonexistent/query_test.png");
        let raw = format!("a=q,f=100,i=98,t=f;{}", path_b64);
        let raw_bytes = raw.as_bytes();
        let cmd = parse_kgp_payload(raw_bytes);
        let resp = grid.handle_command(cmd, raw_bytes, 0, 0);
        assert!(resp.is_some());
        let resp_bytes = resp.unwrap();
        let resp_str = std::str::from_utf8(&resp_bytes).unwrap();
        assert!(
            resp_str.contains("ENOENT"),
            "Should return ENOENT for missing file: {}",
            resp_str
        );
    }

    #[test]
    fn test_query_no_data_still_ok() {
        let mut grid = KittyImageGrid::new();

        // Query with no payload data (just checking support)
        let raw = b"a=q,i=50";
        let cmd = parse_kgp_payload(raw);
        let resp = grid.handle_command(cmd, raw, 0, 0);
        assert!(resp.is_some());
        let resp_bytes = resp.unwrap();
        let resp_str = std::str::from_utf8(&resp_bytes).unwrap();
        assert!(
            resp_str.contains("i=50"),
            "Response should echo i=50: {}",
            resp_str
        );
        assert!(
            resp_str.contains("OK"),
            "No-data query should be OK: {}",
            resp_str
        );
    }

    // ── E2E tests: ApcPreScanner → parse → handle_command ──────────────────

    /// Simulate kittage's exact byte pattern for a multi-chunk image transfer:
    ///   Chunk 1: ESC_G a=T,f=100,s=64,v=64,i=1,q=0,m=1;<base64> ESC\
    ///   Chunk 2: ESC_G m=1;<base64> ESC\
    ///   Chunk 3: ESC_G m=0;<base64> ESC\
    /// After the final chunk, kittage expects: ESC_G i=1;OK ESC\
    #[test]
    fn test_e2e_kittage_multi_chunk_transfer() {
        let mut scanner = ApcPreScanner::new();
        let mut grid = KittyImageGrid::new();

        // Chunk 1: first chunk with full params (like kittage sends)
        let chunk1_bytes = b"\x1b_Ga=T,f=100,s=64,v=64,i=1,q=0,m=1;AAAAAAAAAA\x1b\\";
        let events1 = scanner.scan(chunk1_bytes);
        let payloads1 = collect_payloads(&events1);
        assert_eq!(
            payloads1.len(),
            1,
            "Should extract one KGP payload from chunk 1"
        );

        let cmd1 = parse_kgp_payload(&payloads1[0]);
        assert_eq!(cmd1.params.action, Some(b'T'));
        assert_eq!(cmd1.params.image_id, Some(1));
        assert_eq!(cmd1.params.quiet, Some(0));
        assert_eq!(cmd1.params.more, Some(1));
        let resp1 = grid.handle_command(cmd1, &payloads1[0], 0, 0);
        assert!(
            resp1.is_none(),
            "Intermediate chunk should not generate response"
        );

        // Chunk 2: continuation chunk (only m=1)
        let chunk2_bytes = b"\x1b_Gm=1;BBBBBBBBBB\x1b\\";
        let events2 = scanner.scan(chunk2_bytes);
        let payloads2 = collect_payloads(&events2);
        assert_eq!(payloads2.len(), 1);

        let cmd2 = parse_kgp_payload(&payloads2[0]);
        assert!(
            cmd2.params.action.is_none(),
            "Continuation chunk has no action"
        );
        assert!(
            cmd2.params.image_id.is_none(),
            "Continuation chunk has no image_id"
        );
        assert!(
            cmd2.params.quiet.is_none(),
            "Continuation chunk has no quiet"
        );
        assert_eq!(cmd2.params.more, Some(1));
        let resp2 = grid.handle_command(cmd2, &payloads2[0], 0, 0);
        assert!(
            resp2.is_none(),
            "Intermediate chunk should not generate response"
        );

        // Chunk 3: final chunk (m=0, no other params)
        let chunk3_bytes = b"\x1b_Gm=0;CCCCCC\x1b\\";
        let events3 = scanner.scan(chunk3_bytes);
        let payloads3 = collect_payloads(&events3);
        assert_eq!(payloads3.len(), 1);

        let cmd3 = parse_kgp_payload(&payloads3[0]);
        assert!(
            cmd3.params.action.is_none(),
            "Final continuation chunk has no action"
        );
        assert!(
            cmd3.params.image_id.is_none(),
            "Final continuation chunk has no image_id"
        );
        assert!(
            cmd3.params.quiet.is_none(),
            "Final continuation chunk has no quiet"
        );
        assert_eq!(cmd3.params.more, Some(0));
        let resp3 = grid.handle_command(cmd3, &payloads3[0], 0, 0);

        // This is the key assertion: the final chunk MUST produce a response
        assert!(
            resp3.is_some(),
            "Final chunk MUST generate a response for kittage"
        );
        let resp_bytes = resp3.unwrap();
        let resp_str = std::str::from_utf8(&resp_bytes).unwrap();
        assert!(
            resp_str.starts_with("\x1b_G"),
            "Response must start with ESC_G"
        );
        assert!(resp_str.ends_with("\x1b\\"), "Response must end with ESC\\");
        assert!(
            resp_str.contains("i=1"),
            "Response must contain the image ID: {}",
            resp_str
        );
        assert!(
            resp_str.contains("OK"),
            "Response must contain OK: {}",
            resp_str
        );
    }

    /// Test that when the first chunk specifies q=1 (ErrorsOnly), the final
    /// continuation chunk (which has no q=) should respect the first chunk's
    /// quiet setting and NOT send an OK response.
    /// This tests the hypothesis that quiet should be inherited from the first chunk.
    #[test]
    fn test_e2e_quiet_from_first_chunk_preserved() {
        let mut scanner = ApcPreScanner::new();
        let mut grid = KittyImageGrid::new();

        // First chunk with q=1 (errors only - no OK response expected)
        let chunk1 = b"\x1b_Ga=T,f=100,i=5,q=1,m=1;AAAA\x1b\\";
        let events1 = scanner.scan(chunk1);
        let payloads1 = collect_payloads(&events1);
        let cmd1 = parse_kgp_payload(&payloads1[0]);
        assert_eq!(cmd1.params.quiet, Some(1));
        grid.handle_command(cmd1, &payloads1[0], 0, 0);

        // Final chunk (no q= param)
        let chunk2 = b"\x1b_Gm=0;BBBB\x1b\\";
        let events2 = scanner.scan(chunk2);
        let payloads2 = collect_payloads(&events2);
        let cmd2 = parse_kgp_payload(&payloads2[0]);
        assert!(cmd2.params.quiet.is_none());
        let resp = grid.handle_command(cmd2, &payloads2[0], 0, 0);

        // BUG: Currently, quiet=None on final chunk → unwrap_or(0) → generates OK response.
        // But the first chunk said q=1 (errors only), so OK should NOT be sent.
        // This test documents the expected behavior after the fix.
        assert!(
            resp.is_none(),
            "When first chunk has q=1, final chunk should NOT generate OK response. Got: {:?}",
            resp.map(|r| String::from_utf8_lossy(&r).to_string())
        );
    }

    /// Test that single-chunk transfer (no continuation) with q=0 still works.
    #[test]
    fn test_e2e_single_chunk_with_quiet_zero() {
        let mut scanner = ApcPreScanner::new();
        let mut grid = KittyImageGrid::new();

        let chunk = b"\x1b_Ga=T,f=100,i=10,q=0;AAAA\x1b\\";
        let events = scanner.scan(chunk);
        let payloads = collect_payloads(&events);
        let cmd = parse_kgp_payload(&payloads[0]);
        let resp = grid.handle_command(cmd, &payloads[0], 0, 0);

        assert!(
            resp.is_some(),
            "Single chunk with q=0 must generate response"
        );
        let resp_bytes = resp.unwrap();
        let resp_str = std::str::from_utf8(&resp_bytes).unwrap();
        assert!(resp_str.contains("i=10"));
        assert!(resp_str.contains("OK"));
    }
}
