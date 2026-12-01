-- 0015_disable_default_retention.sql
--
-- image_retention_hours / log_retention_hours 原来的默认值是 24 小时。
--
-- 问题不在默认值本身，而在设置页：它把**所有字段**一起 POST 到 /settings 保存，
-- 所以只要用户点过一次「保存」，24 就被真写进了 system_settings。
-- 之后无论代码里的默认值改成什么，都轮不到它生效 —— 用户的图片照样 24 小时被删。
--
-- 这里把「恰好等于旧默认值 24」的那两行删掉，让它回落到新的默认值 0（永不清理）。
-- 只动这一个精确值，理由：
--   * 用户明确设过别的数字（比如 720）→ 原样保留，那是真的选择；
--   * 用户只是「保存过设置」→ 24 是表单回填的默认值，不是选择，删掉才对。
-- 删掉之后最多是「不再自动清理」，不会删任何东西 —— 出错的方向是安全的。

update system_settings
   set data       = data - 'image_retention_hours',
       updated_at = now()
 where id = 1
   and (data ->> 'image_retention_hours') ~ '^24(\.0+)?$';

update system_settings
   set data       = data - 'log_retention_hours',
       updated_at = now()
 where id = 1
   and (data ->> 'log_retention_hours') ~ '^24(\.0+)?$';
