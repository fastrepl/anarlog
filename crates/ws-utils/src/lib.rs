mod manager;
pub use manager::*;

use std::pin::Pin;
use std::task::{Context, Poll};

use axum::extract::ws::{Message, WebSocket};
use futures_util::{Stream, stream::SplitStream};
use pin_project::pin_project;
use tokio::sync::mpsc::Receiver;

use anlg_audio_utils::{bytes_to_f32_samples, deinterleave_stereo_bytes, mix_audio_f32};
use owhisper_interface::{ControlMessage, ListenInputChunk};

pub enum ParsedWsMessage {
    AudioMono(Vec<f32>),
    AudioDual { ch0: Vec<f32>, ch1: Vec<f32> },
    Control(ControlMessage),
    Empty,
    End,
}

pub fn parse_ws_message(message: &Message, channels: u8) -> ParsedWsMessage {
    match message {
        Message::Binary(data) => {
            if data.is_empty() {
                return ParsedWsMessage::Empty;
            }

            if channels >= 2 {
                let (ch0, ch1) = deinterleave_stereo_bytes(data);
                ParsedWsMessage::AudioDual { ch0, ch1 }
            } else {
                ParsedWsMessage::AudioMono(bytes_to_f32_samples(data))
            }
        }
        Message::Text(data) => {
            if let Ok(ctrl) = serde_json::from_str::<ControlMessage>(data) {
                return ParsedWsMessage::Control(ctrl);
            }

            match serde_json::from_str::<ListenInputChunk>(data) {
                Ok(ListenInputChunk::Audio { data }) => {
                    if data.is_empty() {
                        ParsedWsMessage::Empty
                    } else {
                        ParsedWsMessage::AudioMono(bytes_to_f32_samples(&data))
                    }
                }
                Ok(ListenInputChunk::DualAudio { mic, speaker }) => ParsedWsMessage::AudioDual {
                    ch0: bytes_to_f32_samples(&mic),
                    ch1: bytes_to_f32_samples(&speaker),
                },
                Ok(ListenInputChunk::End) => ParsedWsMessage::End,
                Err(_) => ParsedWsMessage::Empty,
            }
        }
        Message::Close(_) => ParsedWsMessage::End,
        _ => ParsedWsMessage::Empty,
    }
}

#[pin_project]
pub struct WebSocketAudioSource {
    receiver: Option<SplitStream<WebSocket>>,
    sample_rate: u32,
    buffer: Vec<f32>,
    buffer_idx: usize,
}

impl Stream for WebSocketAudioSource {
    type Item = f32;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.project();

        loop {
            if *this.buffer_idx < this.buffer.len() {
                let sample = this.buffer[*this.buffer_idx];
                *this.buffer_idx += 1;
                return Poll::Ready(Some(sample));
            }

            this.buffer.clear();
            *this.buffer_idx = 0;

            let Some(receiver) = this.receiver.as_mut() else {
                return Poll::Ready(None);
            };

            match Pin::new(receiver).poll_next(cx) {
                Poll::Ready(Some(Ok(message))) => match parse_ws_message(&message, 1) {
                    ParsedWsMessage::AudioMono(mut samples) => {
                        if samples.is_empty() {
                            continue;
                        }
                        this.buffer.append(&mut samples);
                        *this.buffer_idx = 0;
                    }
                    ParsedWsMessage::AudioDual { ch0, ch1 } => {
                        let mut mixed = mix_audio_f32(&ch0, &ch1);
                        if mixed.is_empty() {
                            continue;
                        }
                        this.buffer.append(&mut mixed);
                        *this.buffer_idx = 0;
                    }
                    ParsedWsMessage::Control(ControlMessage::CloseStream)
                    | ParsedWsMessage::End => return Poll::Ready(None),
                    ParsedWsMessage::Control(_) | ParsedWsMessage::Empty => continue,
                },
                Poll::Ready(Some(Err(_))) => return Poll::Ready(None),
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl anlg_audio_interface::AsyncSource for WebSocketAudioSource {
    fn as_stream(&mut self) -> impl Stream<Item = f32> + '_ {
        self
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
}

#[pin_project]
pub struct ChannelAudioSource {
    receiver: Option<Receiver<Vec<f32>>>,
    sample_rate: u32,
    buffer: Vec<f32>,
    buffer_idx: usize,
}

impl Stream for ChannelAudioSource {
    type Item = f32;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.project();

        loop {
            if *this.buffer_idx < this.buffer.len() {
                let sample = this.buffer[*this.buffer_idx];
                *this.buffer_idx += 1;
                return Poll::Ready(Some(sample));
            }

            this.buffer.clear();
            *this.buffer_idx = 0;

            let Some(receiver) = this.receiver.as_mut() else {
                return Poll::Ready(None);
            };

            match receiver.poll_recv(cx) {
                Poll::Ready(Some(mut samples)) => {
                    if samples.is_empty() {
                        continue;
                    }
                    this.buffer.append(&mut samples);
                    *this.buffer_idx = 0;
                }
                Poll::Ready(None) => return Poll::Ready(None),
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

impl anlg_audio_interface::AsyncSource for ChannelAudioSource {
    fn as_stream(&mut self) -> impl Stream<Item = f32> + '_ {
        self
    }

    fn sample_rate(&self) -> u32 {
        self.sample_rate
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_emits_control_messages() {
        let msg = Message::Text(r#"{"type":"Finalize"}"#.into());
        assert!(matches!(
            parse_ws_message(&msg, 1),
            ParsedWsMessage::Control(ControlMessage::Finalize)
        ));
    }

    #[test]
    fn close_stream_control_message_ends_audio_stream() {
        let msg = Message::Text(r#"{"type":"CloseStream"}"#.into());
        assert!(matches!(
            parse_ws_message(&msg, 1),
            ParsedWsMessage::Control(ControlMessage::CloseStream)
        ));
    }
}
