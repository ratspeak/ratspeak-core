//! LXST voice commands.

use std::sync::Arc;

use crate::State;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use ratspeak_api::voice::{
    CallAnswered, CallHungUp, CallStarted, MicrophoneAccess, MicrophoneState,
    SendLxmfVoiceMessageArgs, SpeakerRestarted, VoiceAnswerArgs, VoiceCallArgs, VoiceMemoCancelled,
    VoiceMemoDecodeDataArgs, VoiceMemoDecodeStoredArgs, VoiceMemoDraftResponse, VoiceMemoMetadata,
    VoiceMemoPauseArgs, VoiceMemoPlaybackLeaseArgs, VoiceMemoPlaybackResponse,
    VoiceMemoPlaybackStartArgs, VoiceMemoSessionArgs, VoiceMemoStartArgs, VoiceMemoStatus,
    VoicePlaybackStarted, VoicePlaybackStopped, VoiceRestartSpeakerArgs,
    VoiceSetMicrophoneMutedArgs, VoiceSetTalkArgs, VoiceStatus,
};
use tokio::io::AsyncReadExt as _;

use crate::commands::shared::{hex_to_array16, resolve_identity_hash, transport_sender};
use crate::db;
use crate::error::{AppError, AppResult};
use crate::helpers::{active_identity_id, sanitize_text, validate_hex};
use crate::state::{AppState, AttachmentTransferAdmissionError};
use crate::voice_memo::MemoFormat;

const VOICE_MEMO_START_UNAVAILABLE: &str = "Ratspeak couldn't start recording. Check microphone access and the selected input device, then try again.";
const VOICE_MEMO_AUDIO_BUSY: &str =
    "Another app or call is using the microphone. End it, then try recording again.";
const VOICE_MEMO_PLAYBACK_UNAVAILABLE: &str =
    "Ratspeak couldn't play this voice message. Check the selected audio output, then try again.";

fn voice_memo_start_error(error: String) -> AppError {
    let audio_busy = error.contains("using the microphone");
    let reason = if audio_busy {
        "microphone_in_use"
    } else if error.contains("codec") {
        "codec_start_failed"
    } else if error.contains("microphone") || error.contains("Microphone") {
        "microphone_start_failed"
    } else {
        "recorder_start_failed"
    };
    tracing::warn!(reason, "voice message recorder could not start");
    if audio_busy {
        AppError::conflict(VOICE_MEMO_AUDIO_BUSY)
    } else {
        AppError::service_unavailable(VOICE_MEMO_START_UNAVAILABLE)
    }
}

fn voice_memo_session_error(error: String) -> AppError {
    if error.contains("No matching voice memo recording") {
        AppError::conflict(error)
    } else {
        AppError::service_unavailable(error)
    }
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::SetTalk)]
pub async fn voice_set_talk(
    state: State<'_, Arc<AppState>>,
    args: VoiceSetTalkArgs,
) -> AppResult<MicrophoneState> {
    let link_id = hex_to_array16(&args.link_id)
        .ok_or_else(|| AppError::bad_request("Invalid voice Link ID"))?;
    crate::voice::set_talk(state.inner(), link_id, args.serial, args.pressed)
        .map_err(AppError::conflict)
}

fn automatic_voice_mode(state: &AppState, destination: &str) -> AppResult<u8> {
    state
        .lxmf
        .lock()
        .map_err(|_| AppError::internal("Voice format unavailable"))?
        .as_ref()
        .map(|manager| manager.voice_message_format(&state.db, destination))
        .ok_or_else(|| AppError::lxmf_not_initialized("LXMF not initialized"))
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::GetVoiceStatus)]
pub async fn voice_status(state: State<'_, Arc<AppState>>) -> AppResult<VoiceStatus> {
    Ok(crate::voice::voice_status(&state))
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::RequestMicrophoneAccess)]
pub async fn voice_microphone_access() -> AppResult<MicrophoneAccess> {
    crate::microphone::request_access()
        .await
        .map_err(AppError::service_unavailable)
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::StartCall)]
pub async fn voice_call(
    state: State<'_, Arc<AppState>>,
    args: VoiceCallArgs,
) -> AppResult<CallStarted> {
    let hash = args.hash.trim().to_ascii_lowercase();
    if !validate_hex(&hash, 32, 32) {
        return Err(AppError::bad_request(
            "Voice calls require a 16-byte contact or identity hash",
        ));
    }

    let input = hex_to_array16(&hash)
        .ok_or_else(|| AppError::bad_request("Voice calls require a 16-byte hash"))?;
    let remote_identity = resolve_identity_hash(transport_sender(&state).as_ref(), input)
        .await
        .unwrap_or(input);
    // TODO: Warn or block when the contact has not advertised `lxst.telephony`.

    let app_state = state.inner().clone();
    // Calls and voice memos share the platform capture device. Enforce the
    // handoff natively as well as in the WebView so a stale client cannot
    // leave an unseen recorder competing for the microphone.
    crate::voice::reserve_call_audio(&app_state);
    if let Err(error) = crate::voice_memo::cancel_recording(&app_state).await {
        crate::voice::release_call_audio(&app_state);
        return Err(AppError::service_unavailable(error));
    }
    let placed = match crate::voice::call_identity(&app_state, remote_identity).await {
        Ok(placed) => placed,
        Err(error) => {
            crate::voice::release_call_audio(&app_state);
            return Err(AppError::service_unavailable(error));
        }
    };
    Ok(CallStarted {
        ok: true,
        remote_identity: placed.remote_identity,
        remote_lxmf_destination: placed.remote_lxmf_destination,
        profile: placed.profile,
        requested_hash: hash,
        resolved_identity: hex::encode(remote_identity),
        hash_was_resolved: remote_identity != input,
    })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::AnswerCall)]
pub async fn voice_answer(
    state: State<'_, Arc<AppState>>,
    args: VoiceAnswerArgs,
) -> AppResult<CallAnswered> {
    let expected_link_id = hex_to_array16(args.link_id.trim())
        .ok_or_else(|| AppError::bad_request("Voice answer requires the exact incoming link"))?;
    let app_state = state.inner().clone();
    crate::voice::reserve_call_audio(&app_state);
    if let Err(error) = crate::voice_memo::cancel_recording(&app_state).await {
        crate::voice::release_call_audio(&app_state);
        return Err(AppError::service_unavailable(error));
    }
    match crate::voice::answer(&app_state, expected_link_id).await {
        Ok(result) => Ok(result),
        Err(error) => {
            crate::voice::release_call_audio(&app_state);
            Err(AppError::service_unavailable(error))
        }
    }
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::RejectCall)]
pub async fn voice_reject(state: State<'_, Arc<AppState>>) -> AppResult<CallHungUp> {
    let app_state = state.inner().clone();
    crate::voice::reject(&app_state)
        .await
        .map_err(AppError::service_unavailable)
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::HangUp)]
pub async fn voice_hangup(state: State<'_, Arc<AppState>>) -> AppResult<CallHungUp> {
    let app_state = state.inner().clone();
    crate::voice::hangup(&app_state)
        .await
        .map_err(AppError::service_unavailable)
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::SetMicrophoneMuted)]
pub async fn voice_set_microphone_muted(
    state: State<'_, Arc<AppState>>,
    args: VoiceSetMicrophoneMutedArgs,
) -> AppResult<MicrophoneState> {
    crate::voice::set_microphone_muted(&state, args.muted).map_err(AppError::service_unavailable)
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::RestartSpeaker)]
pub async fn voice_restart_speaker(
    state: State<'_, Arc<AppState>>,
    args: VoiceRestartSpeakerArgs,
) -> AppResult<SpeakerRestarted> {
    crate::voice::restart_speaker(&state, args.speakerphone)
        .await
        .map_err(AppError::service_unavailable)
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::StartVoiceMemo)]
pub async fn voice_memo_start(
    state: State<'_, Arc<AppState>>,
    args: Option<VoiceMemoStartArgs>,
) -> AppResult<VoiceMemoStatus> {
    let fence = state.activity_request_fence();
    let _identity = state.identity_switch_lock.lock_routine().await;
    if !state.is_current_activity_origin_fence(fence) {
        return Err(AppError::conflict("Identity changed"));
    }
    let format = if let Some(args) = args {
        let destination = args.dest_hash.to_ascii_lowercase();
        if hex_to_array16(&destination).is_none() {
            return Err(AppError::bad_request("Invalid LXMF destination"));
        }
        let mode = automatic_voice_mode(&state, &destination)?;
        MemoFormat::from_mode(mode).map_err(AppError::bad_request)?
    } else {
        MemoFormat::Opus
    };
    crate::voice_memo::start_recording_format(state.inner(), format)
        .await
        .map_err(voice_memo_start_error)
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::GetVoiceMemoStatus)]
pub async fn voice_memo_status(state: State<'_, Arc<AppState>>) -> AppResult<VoiceMemoStatus> {
    Ok(crate::voice_memo::recording_status(&state))
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::PauseVoiceMemo)]
pub async fn voice_memo_pause(
    state: State<'_, Arc<AppState>>,
    args: VoiceMemoPauseArgs,
) -> AppResult<VoiceMemoStatus> {
    let session_id = crate::voice_memo::parse_recording_session_id(&args.session_id)
        .ok_or_else(|| AppError::bad_request("Voice message recording session is invalid"))?;
    crate::voice_memo::set_paused(&state, session_id, args.paused)
        .await
        .map_err(voice_memo_session_error)
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::StopVoiceMemo)]
pub async fn voice_memo_stop(
    state: State<'_, Arc<AppState>>,
    args: VoiceMemoSessionArgs,
) -> AppResult<VoiceMemoDraftResponse> {
    let session_id = crate::voice_memo::parse_recording_session_id(&args.session_id)
        .ok_or_else(|| AppError::bad_request("Voice message recording session is invalid"))?;
    let draft = crate::voice_memo::stop_recording(&state, session_id)
        .await
        .map_err(voice_memo_session_error)?;
    let size = draft.data.len();
    ensure_outbound_voice_memo_size(size)?;
    let staging_token = Arc::clone(&state)
        .begin_attachment_staging(
            draft.format.filename().to_string(),
            draft.format.mime().to_string(),
            size,
            false,
        )
        .map_err(voice_memo_staging_admission_error)?;
    let staged_state = Arc::clone(&state);
    let staged_token = staging_token.clone();
    let staged_data = draft.data.clone();
    let written = match tokio::task::spawn_blocking(move || {
        staged_state.append_attachment_staging(&staged_token, 0, &staged_data)
    })
    .await
    {
        Ok(Ok(written)) if written == size => written,
        Ok(Ok(_)) => {
            let _ = state.cancel_attachment_staging(&staging_token);
            return Err(AppError::internal("Voice message staging length changed"));
        }
        Ok(Err(error)) => {
            let _ = state.cancel_attachment_staging(&staging_token);
            return Err(match error.kind() {
                std::io::ErrorKind::InvalidInput => {
                    AppError::bad_request("Voice message staging was invalidated")
                }
                _ => AppError::internal("Could not stage voice message"),
            });
        }
        Err(_) => {
            let _ = state.cancel_attachment_staging(&staging_token);
            return Err(AppError::internal("voice message staging task panicked"));
        }
    };
    debug_assert_eq!(written, size);
    Ok(VoiceMemoDraftResponse {
        audio_mode: draft.format.mode(),
        session_id: args.session_id,
        staging_token,
        filename: draft.format.filename().to_string(),
        mime: draft.format.mime().to_string(),
        data_base64: B64.encode(&draft.data),
        size,
        duration_ms: draft.duration_ms,
        waveform: draft.waveform,
    })
}

fn voice_memo_staging_admission_error(error: AttachmentTransferAdmissionError) -> AppError {
    match error {
        AttachmentTransferAdmissionError::Busy => {
            AppError::conflict("Another media transfer is already active")
        }
        AttachmentTransferAdmissionError::MemoryPressure => {
            AppError::service_unavailable("Media transfers are paused while memory recovers")
        }
        AttachmentTransferAdmissionError::TooLarge => {
            AppError::bad_request("Voice message exceeds the supported size")
        }
        AttachmentTransferAdmissionError::Storage => {
            AppError::internal("Could not create private voice message staging")
        }
    }
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::CancelVoiceMemo)]
pub async fn voice_memo_cancel(
    state: State<'_, Arc<AppState>>,
    args: VoiceMemoSessionArgs,
) -> AppResult<VoiceMemoCancelled> {
    let session_id = crate::voice_memo::parse_recording_session_id(&args.session_id)
        .ok_or_else(|| AppError::bad_request("Voice message recording session is invalid"))?;
    crate::voice_memo::cancel_recording_session(&state, session_id)
        .await
        .map_err(voice_memo_session_error)?;
    Ok(VoiceMemoCancelled {
        ok: true,
        session_id: args.session_id,
    })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::SendVoiceMessage)]
pub async fn send_lxmf_voice_message(
    state: State<'_, Arc<AppState>>,
    args: SendLxmfVoiceMessageArgs,
) -> AppResult<ratspeak_api::messaging::SendOutcome> {
    // Capture origin before taking the stage or awaiting I/O. A token acquired
    // in one identity must never be admitted by a replacement manager, even if
    // the caller did not supply an optimistic client message identifier.
    let fence = state.activity_request_fence();
    let identity_id = active_identity_id(&state);
    if identity_id.is_empty() {
        return Err(AppError::conflict("No active identity"));
    }
    let client_msg_id =
        crate::commands::messaging::normalize_lxmf_client_msg_id(args.client_msg_id.as_deref())?;
    crate::commands::messaging::written_identity_is_active(&state, args.identity_hash.as_deref())?;
    let client_send =
        crate::commands::messaging::begin_lxmf_client_send(&state, client_msg_id.as_ref())?;
    // The clip is gone after the send that took it, so a retry of that send
    // finds the message it made.
    let Some(clip) = state.take_retryable_attachment_staging(&args.staging_token) else {
        if let Some(earlier) =
            crate::commands::messaging::earlier_client_send(&state, client_msg_id.as_deref())
                .await?
        {
            return Ok(earlier);
        }
        return Err(AppError::bad_request(
            "Voice message staging is incomplete or expired",
        ));
    };
    let mut staged = Some(clip);
    let result = async {
        let clip = staged.as_ref().expect("preparation owns its clip");
        let format = staged_voice_format(&clip.file_name, &clip.mime)
            .ok_or_else(|| AppError::bad_request("Voice message staging is invalid"))?;
        if clip.is_image
            || (format == MemoFormat::Compact
                && clip.declared_size > crate::voice_memo::compact::RECORD_BYTES)
        {
            return Err(AppError::bad_request("Voice message staging is invalid"));
        }
        ensure_outbound_voice_memo_size(clip.declared_size)?;
        let dest_hash = sanitize_text(&args.dest_hash, 128).to_ascii_lowercase();
        if hex_to_array16(&dest_hash).is_none() {
            return Err(AppError::new(
                "invalid_destination",
                "Invalid LXMF destination",
            ));
        }
        let delivery_pref =
            crate::commands::messaging::parse_delivery_preference(args.delivery_method.as_deref())?;
        crate::commands::messaging::validate_stored_delivery_preference(
            &state,
            &dest_hash,
            delivery_pref,
        )?;
        let audio_bytes = read_bounded_voice_memo(clip.path.clone()).await?;
        if audio_bytes.len() != clip.declared_size {
            return Err(AppError::new(
                "audio_storage_failed",
                "Staged voice message length changed",
            ));
        }
        let inspection_bytes = audio_bytes.clone();
        tokio::task::spawn_blocking(move || {
            crate::voice_memo::inspect_voice_memo_format(&inspection_bytes, format)
        })
        .await
        .map_err(|_| AppError::internal("Voice message validation task panicked"))?
        .map_err(|_| AppError::bad_request("Voice message is not valid bounded audio"))?;
        crate::commands::messaging::queue_prepared_audio(
            Arc::clone(&state),
            dest_hash,
            delivery_pref,
            audio_bytes,
            format.mode(),
            &mut staged,
            crate::commands::messaging::VoiceSendOrigin {
                client_msg_id,
                fence,
                identity_id: identity_id.clone(),
                client_send,
                thread: crate::commands::messaging::parse_conversation_thread(
                    args.thread.as_deref(),
                )?,
            },
        )
        .await
    }
    .await;
    if let Err(error) = &result
        && let Some(clip) = staged.take()
    {
        let _identity = state.identity_switch_lock.lock_routine().await;
        if state.current_identity_session_generation() == fence.identity_session_generation()
            && active_identity_id(&state) == identity_id
            && !matches!(error.code.as_str(), "bad_request" | "invalid_destination")
            && state.restore_attachment_staging(clip)
        {
            return Err(AppError::new(
                "voice_retryable",
                "Couldn't send this voice message. Your recording is ready to retry.",
            ));
        }
    }
    result
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::StartVoiceMemoPlayback)]
pub async fn voice_memo_playback_start(
    state: State<'_, Arc<AppState>>,
    args: VoiceMemoPlaybackStartArgs,
) -> AppResult<VoicePlaybackStarted> {
    {
        let (data, format) = match (args.data_base64, args.stored_name) {
            (Some(encoded), None) => {
                let max_encoded = crate::voice_memo::VOICE_MEMO_MAX_AUDIO_BYTES
                    .div_ceil(3)
                    .saturating_mul(4);
                if encoded.len() > max_encoded {
                    return Err(AppError::bad_request("Voice memo data is too large"));
                }
                let data = B64
                    .decode(encoded)
                    .map_err(|_| AppError::bad_request("Voice memo data is not valid base64"))?;
                ensure_voice_memo_container_size(data.len())?;
                (
                    data,
                    MemoFormat::from_mode(args.audio_mode.unwrap_or(0x10))
                        .map_err(AppError::bad_request)?,
                )
            }
            (None, Some(stored_name)) => load_stored_voice(&state, &stored_name).await?,
            _ => {
                return Err(AppError::bad_request(
                    "Voice message playback requires exactly one native source",
                ));
            }
        };
        let app_state = state.inner().clone();
        let started =
            crate::voice_memo::start_native_playback(&app_state, data, args.position_ms, format)
                .await
                .map_err(|error| {
                    if error.contains("using audio") || error.contains("being recorded") {
                        AppError::conflict(error)
                    } else {
                        tracing::warn!(
                            reason = "native_output_failed",
                            "voice message playback failed"
                        );
                        AppError::service_unavailable(VOICE_MEMO_PLAYBACK_UNAVAILABLE)
                    }
                })?;
        Ok(started)
    }
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::StopVoiceMemoPlayback)]
pub async fn voice_memo_playback_session_stop(
    state: State<'_, Arc<AppState>>,
    args: VoiceMemoPlaybackLeaseArgs,
) -> AppResult<VoicePlaybackStopped> {
    let lease_id = crate::voice_memo::parse_playback_lease_id(&args.lease_id)
        .ok_or_else(|| AppError::bad_request("Voice message playback lease is invalid"))?;
    let position_ms = crate::voice_memo::stop_native_playback(&state, lease_id)
        .await
        .map_err(AppError::service_unavailable)?;
    Ok(VoicePlaybackStopped {
        ok: true,
        released: position_ms.is_some(),
        position_ms,
        lease_id: args.lease_id,
    })
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::DecodeVoiceMemoData)]
pub async fn voice_memo_decode_data(
    state: State<'_, Arc<AppState>>,
    args: VoiceMemoDecodeDataArgs,
) -> AppResult<VoiceMemoPlaybackResponse> {
    let max_encoded = crate::voice_memo::VOICE_MEMO_MAX_AUDIO_BYTES
        .div_ceil(3)
        .saturating_mul(4);
    if args.data_base64.len() > max_encoded {
        return Err(AppError::bad_request("Voice memo data is too large"));
    }
    let data = B64
        .decode(args.data_base64)
        .map_err(|_| AppError::bad_request("Voice memo data is not valid base64"))?;
    ensure_voice_memo_container_size(data.len())?;
    decode_voice_memo_response(
        &state,
        data,
        MemoFormat::from_mode(args.audio_mode.unwrap_or(0x10)).map_err(AppError::bad_request)?,
    )
    .await
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::DecodeStoredVoiceMemo)]
pub async fn voice_memo_decode_stored(
    state: State<'_, Arc<AppState>>,
    args: VoiceMemoDecodeStoredArgs,
) -> AppResult<VoiceMemoPlaybackResponse> {
    let (data, format) = load_stored_voice(&state, &args.stored_name).await?;
    decode_voice_memo_response(&state, data, format).await
}

#[ratspeak_host_macros::command(contract = ratspeak_api::voice::InspectStoredVoiceMemo)]
pub async fn voice_memo_inspect_stored(
    state: State<'_, Arc<AppState>>,
    args: VoiceMemoDecodeStoredArgs,
) -> AppResult<VoiceMemoMetadata> {
    let identity = active_identity_id(&state);
    let (data, format) = load_stored_voice(&state, &args.stored_name).await?;
    let waveforms = &state.inner().voice_memo_waveforms;
    let cached = waveforms.get(&identity, &args.stored_name);
    // Decoded once, on the first display: the audio is the waveform's only
    // source, whoever recorded it.
    let _decode = match cached {
        Some(_) => None,
        None => Some(waveforms.decode_lock.lock().await),
    };
    let cached = cached.or_else(|| waveforms.get(&identity, &args.stored_name));
    let (mut metadata, waveform) = tokio::task::spawn_blocking(move || {
        let metadata = crate::voice_memo::inspect_voice_memo_format(&data, format)?;
        let waveform = match cached {
            Some(waveform) => waveform,
            // A waveform that will not decode draws flat; the message still plays or says why.
            None => crate::voice_memo::voice_memo_waveform(&data, format)
                .unwrap_or_default()
                .into(),
        };
        Ok::<_, String>((metadata, waveform))
    })
    .await
    .map_err(|_| AppError::internal("Voice memo inspector task panicked"))?
    .map_err(AppError::bad_request)?;
    waveforms.insert(
        &identity,
        &args.stored_name,
        std::sync::Arc::clone(&waveform),
    );
    metadata.waveform = waveform.to_vec();
    Ok(metadata)
}

fn staged_voice_format(filename: &str, mime: &str) -> Option<MemoFormat> {
    [MemoFormat::Opus, MemoFormat::Compact]
        .into_iter()
        .find(|format| format.filename() == filename && format.mime() == mime)
}
async fn load_stored_voice(
    state: &Arc<AppState>,
    stored_name: &str,
) -> AppResult<(Vec<u8>, MemoFormat)> {
    let fence = state.activity_request_fence();
    let _identity = state.identity_switch_lock.lock_routine().await;
    if !state.is_current_activity_origin_fence(fence) {
        return Err(AppError::conflict("Identity changed"));
    }
    let identity = active_identity_id(state);
    let name = stored_name.to_owned();
    let mode = db::spawn_db(state.db.clone(), move |pool| {
        db::stored_audio_mode(&pool, &identity, &name)
    })
    .await
    .map_err(|_| AppError::internal("Audio lookup task stopped"))?
    .map_err(|_| AppError::not_found("Voice memo not found"))?;
    let format = MemoFormat::from_mode(mode).map_err(AppError::bad_request)?;
    let data = super::messaging::read_stored_file(state, stored_name, |file| {
        use std::io::Read;
        let most = crate::voice_memo::VOICE_MEMO_MAX_AUDIO_BYTES as u64;
        if file.len() > most {
            return Some(Err(file.len()));
        }
        let mut data = Vec::with_capacity(file.len() as usize);
        file.take(most + 1).read_to_end(&mut data).ok()?;
        Some(Ok(data))
    })
    .await
    .map_err(|_| AppError::not_found("Voice memo not found"))?
    .map_err(|_| AppError::bad_request("Voice memo data is too large"))?;
    ensure_voice_memo_container_size(data.len())?;
    Ok((data, format))
}

fn ensure_voice_memo_container_size(size: usize) -> AppResult<()> {
    if size > crate::voice_memo::VOICE_MEMO_MAX_AUDIO_BYTES {
        return Err(AppError::bad_request("Voice memo data is too large"));
    }
    Ok(())
}

fn ensure_outbound_voice_memo_size(size: usize) -> AppResult<()> {
    if size == 0 || size > crate::voice_memo::VOICE_MEMO_MAX_GENERATED_OGG_BYTES {
        return Err(AppError::bad_request(
            "Voice message staging is outside the recorder bound",
        ));
    }
    Ok(())
}

async fn read_bounded_voice_memo(path: std::path::PathBuf) -> AppResult<Vec<u8>> {
    let metadata = tokio::fs::metadata(&path)
        .await
        .map_err(|_| AppError::not_found("Voice memo not found"))?;
    let size = usize::try_from(metadata.len())
        .map_err(|_| AppError::bad_request("Voice memo data is too large"))?;
    ensure_voice_memo_container_size(size)?;
    let mut data = Vec::with_capacity(size);
    tokio::fs::File::open(path)
        .await
        .map_err(|_| AppError::not_found("Voice memo not found"))?
        .take((crate::voice_memo::VOICE_MEMO_MAX_AUDIO_BYTES as u64) + 1)
        .read_to_end(&mut data)
        .await
        .map_err(|_| AppError::not_found("Voice memo not found"))?;
    // Bound the read as well as checking metadata, since the private file could
    // have been replaced or grown between those operations.
    ensure_voice_memo_container_size(data.len())?;
    Ok(data)
}

async fn decode_voice_memo_response(
    state: &AppState,
    data: Vec<u8>,
    format: MemoFormat,
) -> AppResult<VoiceMemoPlaybackResponse> {
    ensure_voice_memo_container_size(data.len())?;
    let _decode = state.voice_memo_decode_lock.lock().await;
    let playback = tokio::task::spawn_blocking(move || {
        crate::voice_memo::decode_voice_memo_format(&data, format)
    })
    .await
    .map_err(|_| AppError::internal("Voice memo decoder task panicked"))?
    .map_err(AppError::bad_request)?;
    Ok(VoiceMemoPlaybackResponse {
        mime: "audio/wav".to_string(),
        data_base64: B64.encode(&playback.wav_data),
        duration_ms: playback.duration_ms,
        waveform: playback.waveform,
        sample_rate_hz: playback.sample_rate_hz,
        channels: playback.channels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_memo_start_errors_do_not_expose_audio_backend_diagnostics() {
        let error = voice_memo_start_error(
            "Failed to read microphone configuration: backend-specific CoreAudio failure"
                .to_string(),
        );

        assert_eq!(error.code, "service_unavailable");
        assert_eq!(error.message, VOICE_MEMO_START_UNAVAILABLE);
        assert!(!error.message.contains("CoreAudio"));
        assert!(!error.message.contains("backend"));
    }

    #[test]
    fn voice_memo_start_reports_reviewed_microphone_contention() {
        let error =
            voice_memo_start_error("Another app or call is using the microphone".to_string());

        assert_eq!(error.code, "conflict");
        assert_eq!(error.message, VOICE_MEMO_AUDIO_BUSY);
    }

    #[test]
    fn voice_memo_container_limit_rejects_only_oversize() {
        assert!(
            ensure_voice_memo_container_size(crate::voice_memo::VOICE_MEMO_MAX_AUDIO_BYTES).is_ok()
        );
        let error =
            ensure_voice_memo_container_size(crate::voice_memo::VOICE_MEMO_MAX_AUDIO_BYTES + 1)
                .expect_err("oversized memo must be rejected before decode");
        assert_eq!(error.code, "bad_request");
    }

    #[test]
    fn outbound_voice_memo_uses_the_generated_ogg_bound() {
        assert!(ensure_outbound_voice_memo_size(1).is_ok());
        assert!(
            ensure_outbound_voice_memo_size(crate::voice_memo::VOICE_MEMO_MAX_GENERATED_OGG_BYTES)
                .is_ok()
        );
        assert!(ensure_outbound_voice_memo_size(0).is_err());
        assert!(
            ensure_outbound_voice_memo_size(
                crate::voice_memo::VOICE_MEMO_MAX_GENERATED_OGG_BYTES + 1
            )
            .is_err()
        );
    }

    #[tokio::test]
    async fn stored_voice_memo_is_rejected_from_metadata_before_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("oversize.opus");
        let file = std::fs::File::create(&path).expect("create sparse fixture");
        file.set_len((crate::voice_memo::VOICE_MEMO_MAX_AUDIO_BYTES + 1) as u64)
            .expect("set sparse fixture length");
        drop(file);

        let error = read_bounded_voice_memo(path.clone())
            .await
            .expect_err("metadata size must reject the file before reading it");
        assert_eq!(error.code, "bad_request");
    }
}
