-- The client's buddy history contains 50 messages. Reject overflow without evicting unread mail.
INSERT INTO BuddyMessages (PlayerID, SenderID, MessageText, RequestID)
SELECT $1, $2, $3, $4
WHERE EXISTS (SELECT 1 FROM Players WHERE PlayerID = $1)
  AND NOT EXISTS (SELECT 1 FROM Blocks WHERE PlayerID = $1 AND BlockedPlayerID = $2)
  AND ((SELECT COUNT(*) FROM BuddyMessages WHERE PlayerID = $1) < 50
       OR EXISTS (SELECT 1 FROM BuddyMessages WHERE RequestID = $4))
ON CONFLICT (RequestID) DO UPDATE SET RequestID = excluded.RequestID;
