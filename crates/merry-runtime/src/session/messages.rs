use super::{ModelTurnId, SessionState, UserInputOrigin};
#[cfg(test)]
use crate::UserMessageInput;
use crate::{RuntimeError, StoredMediaRef};

impl SessionState {
    #[cfg(test)]
    pub(crate) fn record_user_message_body(
        &mut self,
        turn_id: ModelTurnId,
        text: &str,
    ) -> Result<(), RuntimeError> {
        let message = UserMessageInput::text_only(text)?;
        self.record_user_message(turn_id, &message)
    }

    #[cfg(test)]
    pub(crate) fn record_user_message(
        &mut self,
        turn_id: ModelTurnId,
        message: &UserMessageInput,
    ) -> Result<(), RuntimeError> {
        let media = message
            .media()
            .iter()
            .map(|m| StoredMediaRef::from_user_media_sync(m, &self.media_artifacts))
            .collect::<Result<Vec<_>, _>>()?;
        self.record_user_message_stored(turn_id, message.text(), media)
    }

    pub(crate) fn record_user_message_stored(
        &mut self,
        turn_id: ModelTurnId,
        text: &str,
        media: Vec<StoredMediaRef>,
    ) -> Result<(), RuntimeError> {
        let mut transcript = self.transcript.clone();
        transcript.push_user_message_with_media(
            turn_id,
            text.into(),
            media,
            UserInputOrigin::ExternalUser,
        )?;
        self.transcript = transcript;
        Ok(())
    }
}
