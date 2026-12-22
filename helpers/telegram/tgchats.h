#ifndef TGCHATS_H
#define TGCHATS_H
#include <stdbool.h>
#include <stdint.h>
#include <yyjson.h>

extern int tg_client;

/* Call once authorization is ready: sends the known chats and loads the list. */
void tg_ready(void);
/* The known chats and people: TDLib's thread changes them, commands and calls
 * (other threads) read them. Held around tg_update, tg_ready and
 * tg_user_name's result; the tg_cmd_ functions take it themselves. */
void tg_lock(void);
void tg_unlock(void);
/* Handle a TDLib object; false when it isn't a chat/message one. */
bool tg_update(const char *type, yyjson_val *obj, const char *extra);

/* id (here and below): the command's, for its answers' `for`; NULL = none */
void tg_cmd_history(int64_t chat, int32_t topic, int64_t before, int limit, const char *id);
/* the messages around one, or (after) those newer than it */
void tg_cmd_history_near(int64_t chat, int32_t topic, int64_t message, bool after, int limit, const char *id);
/* people, bots, groups, channels, messages and files with these words:
 * `found` and `message` events, then `find_done`; more: what is only looked
 * for when asked twice (who has a phone number) */
void tg_cmd_find(const char *query, bool more, const char *id);
/* the answer to a part of it (or not: false) */
bool tg_find_answer(const char *type, yyjson_val *obj, const char *extra);
/* messages containing query, in a chat (its topic) or, with uichat NULL, in
 * all: `message` events and `search_done` */
void tg_cmd_search(const char *uichat, const char *query, int limit, const char *id);
/* any TDLib request (an object with its @type), answered to `id` with a `td`
 * event; one that sends a message answers with `sent` once it is out */
void tg_cmd_td(yyjson_val *request, const char *id);
/* the answer to one (or not: false) */
bool tg_td_answer(const char *type, yyjson_val *obj, const char *extra);
/* the id in an @extra of a command that had one, else NULL */
const char *tg_extra_id(const char *extra);
void tg_cmd_topics(int64_t chat);
/* mentions: [{"text","id"}] picked with @ (NULL = none) */
void tg_cmd_send(int64_t chat, int32_t topic, const char *text, int64_t reply_to, yyjson_val *mentions, const char *id);
/* people in a chat matching query: a `members` event */
void tg_cmd_members(const char *uichat, const char *query);
/* an inline bot (@pic, @gif…): its results as the picker's "inline" section
 * and an `inline` event */
void tg_cmd_inline(const char *uichat, const char *bot, const char *query);
/* the next page of an inline bot's results */
void tg_cmd_inline_more(const char *uichat, const char *bot, const char *query, const char *offset);
/* an inline bot's hint: `inline_hint` event */
void tg_cmd_inline_hint(const char *uichat, const char *bot);
/* vote in a poll: option ids (indexes); none = take the vote back */
void tg_cmd_vote(int64_t chat, int64_t msg, yyjson_val *options);
/* a bot's callback button pressed (its data, base64 as TDLib gives it) */
void tg_cmd_press(int64_t chat, int64_t msg, const char *data);
/* the commands of the bot in this chat: a `commands` event */
void tg_cmd_commands(const char *uichat);
void tg_cmd_send_inline(int64_t chat, int32_t topic, const char *query_id, const char *result_id, int64_t reply_to);
void tg_cmd_send_file(int64_t chat, int32_t topic, const char *path, const char *caption, int64_t reply_to, const char *id);
void tg_cmd_get(int64_t chat, int64_t message);
void tg_cmd_info(int64_t chat);
void tg_cmd_stickers(void);
void tg_cmd_custom_emoji(const char *ids);
void tg_cmd_react(int64_t chat, int64_t message, const char *emoji, bool on);
void tg_cmd_reaction_choices(int64_t chat, int64_t message);
void tg_cmd_edit(int64_t chat, int64_t message, const char *text, bool caption);
void tg_cmd_delete(int64_t chat, int64_t message, bool revoke);
void tg_cmd_sticker_set(int64_t set);
void tg_cmd_send_known(int64_t chat, int32_t topic, bool gif, int64_t file, int64_t w, int64_t h, int64_t duration, const char *emoji, int64_t reply_to);
void tg_cmd_read(int64_t chat, int64_t message);
void tg_cmd_download(int64_t file);
/* a person's name ("" when unknown) */
const char *tg_user_name(int64_t id);
#endif
