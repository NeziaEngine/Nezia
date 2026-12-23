//! ボイス全体への操作。Playing 単位の操作は `playing_api` (解決は `control.rs`)。

use crate::command::Command;

use super::super::SoundEngine;

impl SoundEngine {
    /// すべてのボイスを停止し、未実行の遅延付きアクションを捨てる。
    ///
    /// 全ボイスが `VoiceEnded { reason: StopAll }` で終わり、すべての Playing が終わる。
    /// 要求として積むので、同じフレームでこれより前に呼んだ再生も止まり、後に呼んだ再生は鳴る。
    #[must_use]
    pub fn stop_all(&mut self) -> bool {
        self.queue_command(Command::StopAll)
    }
}
