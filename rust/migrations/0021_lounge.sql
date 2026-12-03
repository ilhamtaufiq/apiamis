-- Lounge: story bebas semua pengguna (terpisah dari tbl_lapangan_post yang wajib terikat paket pekerjaan).
-- Like dan komentar polimorfik untuk story Lounge dan pengumuman (tbl_informasi).
CREATE TABLE tbl_lounge_story (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  user_id BIGINT UNSIGNED NOT NULL,
  caption VARCHAR(500) NULL,
  created_at TIMESTAMP NULL DEFAULT NULL,
  updated_at TIMESTAMP NULL DEFAULT NULL,
  PRIMARY KEY (id),
  KEY tbl_lounge_story_user_id_index (user_id),
  KEY tbl_lounge_story_created_at_index (created_at),
  CONSTRAINT tbl_lounge_story_user_id_foreign FOREIGN KEY (user_id)
    REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

-- Like polimorfik.
CREATE TABLE tbl_lounge_like (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  user_id BIGINT UNSIGNED NOT NULL,
  likeable_type VARCHAR(50) NOT NULL,
  likeable_id BIGINT UNSIGNED NOT NULL,
  created_at TIMESTAMP NULL DEFAULT NULL,
  PRIMARY KEY (id),
  UNIQUE KEY tbl_lounge_like_unique (user_id, likeable_type, likeable_id),
  KEY tbl_lounge_like_target_index (likeable_type, likeable_id),
  CONSTRAINT tbl_lounge_like_user_foreign FOREIGN KEY (user_id)
    REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;

-- Komentar polimorfik (flat, tanpa thread).
CREATE TABLE tbl_lounge_comment (
  id BIGINT UNSIGNED NOT NULL AUTO_INCREMENT,
  user_id BIGINT UNSIGNED NOT NULL,
  commentable_type VARCHAR(50) NOT NULL,
  commentable_id BIGINT UNSIGNED NOT NULL,
  body VARCHAR(1000) NOT NULL,
  created_at TIMESTAMP NULL DEFAULT NULL,
  updated_at TIMESTAMP NULL DEFAULT NULL,
  PRIMARY KEY (id),
  KEY tbl_lounge_comment_target_index (commentable_type, commentable_id),
  KEY tbl_lounge_comment_user_id_index (user_id),
  CONSTRAINT tbl_lounge_comment_user_foreign FOREIGN KEY (user_id)
    REFERENCES users (id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_unicode_ci;
