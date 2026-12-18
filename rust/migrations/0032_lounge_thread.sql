-- 0032_lounge_thread: utas bersarang, reaksi, resolved, edit, hapus lunak, dan mention Lounge.
-- Aditif saja, data existing tidak diubah: komentar lama menjadi balasan tingkat 1
-- (parent_id NULL), like lama tetap, story/komentar lama belum terhapus dan belum diedit.
-- edited_at ditambah agar flag edited tidak bergantung pada updated_at yang juga
-- berubah oleh resolved/mention.
ALTER TABLE tbl_lounge_story
  ADD COLUMN resolved_comment_id BIGINT UNSIGNED NULL,
  ADD COLUMN edited_at TIMESTAMP NULL DEFAULT NULL,
  ADD COLUMN deleted_at TIMESTAMP NULL DEFAULT NULL,
  ADD KEY tbl_lounge_story_deleted_at_index (deleted_at),
  ADD KEY tbl_lounge_story_resolved_comment_index (resolved_comment_id),
  ADD CONSTRAINT tbl_lounge_story_resolved_comment_foreign FOREIGN KEY (resolved_comment_id)
    REFERENCES tbl_lounge_comment (id) ON DELETE SET NULL;

ALTER TABLE tbl_lounge_comment
  ADD COLUMN parent_id BIGINT UNSIGNED NULL,
  ADD COLUMN edited_at TIMESTAMP NULL DEFAULT NULL,
  ADD COLUMN deleted_at TIMESTAMP NULL DEFAULT NULL,
  ADD KEY tbl_lounge_comment_parent_id_index (parent_id),
  ADD KEY tbl_lounge_comment_deleted_at_index (deleted_at),
  ADD CONSTRAINT tbl_lounge_comment_parent_foreign FOREIGN KEY (parent_id)
    REFERENCES tbl_lounge_comment (id) ON DELETE SET NULL;

-- Reaksi selain like hati: thumbs, party, insight. Satu baris per user per
-- target per reaksi, toggle menghapus barisnya.
CREATE TABLE tbl_lounge_reaction (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  user_id BIGINT UNSIGNED NOT NULL,
  target_type VARCHAR(50) NOT NULL,
  target_id BIGINT UNSIGNED NOT NULL,
  reaction VARCHAR(20) NOT NULL,
  created_at TIMESTAMP NULL DEFAULT NULL,
  updated_at TIMESTAMP NULL DEFAULT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY tbl_lounge_reaction_unique (user_id, target_type, target_id, reaction),
  KEY tbl_lounge_reaction_target_index (target_type, target_id),
  CONSTRAINT tbl_lounge_reaction_user_foreign FOREIGN KEY (user_id)
    REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

-- Mention user pada story atau komentar Lounge. Baris disinkronkan saat edit,
-- hanya mention yang baru ditambah yang menerima notifikasi.
CREATE TABLE tbl_lounge_mention (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  target_type VARCHAR(50) NOT NULL,
  target_id BIGINT UNSIGNED NOT NULL,
  mentioned_user_id BIGINT UNSIGNED NOT NULL,
  mentioned_by BIGINT UNSIGNED NOT NULL,
  created_at TIMESTAMP NULL DEFAULT NULL,
  updated_at TIMESTAMP NULL DEFAULT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY tbl_lounge_mention_unique (target_type, target_id, mentioned_user_id),
  KEY tbl_lounge_mention_user_index (mentioned_user_id),
  CONSTRAINT tbl_lounge_mention_user_foreign FOREIGN KEY (mentioned_user_id)
    REFERENCES users (id) ON DELETE CASCADE,
  CONSTRAINT tbl_lounge_mention_by_foreign FOREIGN KEY (mentioned_by)
    REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
