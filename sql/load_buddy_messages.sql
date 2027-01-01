SELECT MessageID, SenderID, MessageText FROM BuddyMessages
WHERE PlayerID = $1 ORDER BY MessageID;
