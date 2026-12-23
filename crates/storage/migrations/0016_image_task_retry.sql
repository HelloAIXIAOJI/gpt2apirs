-- 0016_image_task_retry.sql
-- 让失败任务可以「重试」，并且重启后仍能重试。
--
-- 原来任务行只存了展示用的字段（prompt/model/n/format），没存：
--   * 这是文生图还是图生图（kind）；
--   * 完整请求参数（quality / size 这些只进了提示词，没落库）；
--   * 图生图的参考图（只在内存里，进程一重启就没了）。
-- 所以「重试」按钮就算加上也重建不出请求。

alter table image_tasks
    add column if not exists kind text not null default 'generate',
    add column if not exists request jsonb,
    add column if not exists reference_paths jsonb not null default '[]'::jsonb;

comment on column image_tasks.kind is 'generate 或 edit，决定重试走哪条链路';
comment on column image_tasks.request is '提交时的用户请求快照（JSON），重试用它重建请求';
comment on column image_tasks.reference_paths is '图生图参考图的内容寻址路径，重试时从这里读回字节';
