/*
 * masil UI layer: saved choices and the built-in layer, loaded before the user
 * configuration files when masil is started without -f.
 */

#include <sys/types.h>
#include <sys/stat.h>
#include <sys/wait.h>

#include <ctype.h>
#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#ifdef __APPLE__
#include <libproc.h>
#endif

#include "tmux.h"
#include "masil-bridge.h"

static const char masil_ui_layer[] =
#include "masil-ui-layer.h"
;

/* Cleared by -f; the layer and saved choices are then not loaded. */
int	masil_ui_enabled = 1;

#define MASIL_WORKSPACE_CLOSE_BATCH 128

struct masil_workspace_close_item {
	char	*kind;
	char	*id;
	char	*sequence;
	TAILQ_ENTRY(masil_workspace_close_item) entry;
};
TAILQ_HEAD(masil_workspace_close_items, masil_workspace_close_item);

struct masil_workspace_close_batch {
	u_int	 count;
	u_int	 attempts;
	char	*kind[MASIL_WORKSPACE_CLOSE_BATCH];
	char	*id[MASIL_WORKSPACE_CLOSE_BATCH];
	char	*sequence[MASIL_WORKSPACE_CLOSE_BATCH];
	struct event timeout;
};

static struct masil_workspace_close_items masil_workspace_close_pending =
    TAILQ_HEAD_INITIALIZER(masil_workspace_close_pending);
static struct masil_workspace_close_batch *masil_workspace_close_active;
static struct job *masil_workspace_close_job;
uint64_t masil_workspace_close_sequence;

static void	masil_workspace_close_start(void);

static const char *
masil_workspace_close_agent(void)
{
	struct options_entry	*agent, *layer;
	const char		*value;

	if (!masil_ui_enabled)
		return (NULL);
	layer = options_get(global_s_options, "@masil-ui");
	if (layer != NULL && strcmp(options_get_string(global_s_options,
	    "@masil-ui"), "off") == 0)
		return (NULL);
	agent = options_get(global_s_options, "@masil-agent");
	if (agent == NULL || *(value = options_get_string(global_s_options,
	    "@masil-agent")) == '\0')
		return (NULL);
	return (value);
}

static void
masil_workspace_close_batch_free(struct masil_workspace_close_batch *batch)
{
	u_int	i;

	if (evtimer_initialized(&batch->timeout))
		evtimer_del(&batch->timeout);
	for (i = 0; i < batch->count; i++) {
		free(batch->kind[i]);
		free(batch->id[i]);
		free(batch->sequence[i]);
	}
	free(batch);
}

static void
masil_workspace_close_output(struct job *job)
{
	struct evbuffer	*input = job_get_event(job)->input;

	evbuffer_drain(input, EVBUFFER_LENGTH(input));
}

static void
masil_workspace_close_diagnostic(const char *message)
{
	log_debug("warning: %s", message);
	server_add_message("warning: %s", message);
	options_set_string(global_s_options, "@masil-workspace-close-error", 0,
	    "%s", message);
}

static void
masil_workspace_close_failed(struct masil_workspace_close_batch *batch,
    const char *reason)
{
	struct masil_workspace_close_item *item;
	u_int	 count = batch->count;
	char	*message;

	/* A broken helper must not delay exit once per queued batch. */
	while ((item = TAILQ_FIRST(&masil_workspace_close_pending)) != NULL) {
		TAILQ_REMOVE(&masil_workspace_close_pending, item, entry);
		free(item->kind);
		free(item->id);
		free(item->sequence);
		free(item);
		count++;
	}
	xasprintf(&message, "record-close helper failed for %u workspace "
	    "close%s: %s", count, count == 1 ? "" : "s", reason);
	masil_workspace_close_diagnostic(message);
	free(message);

	masil_workspace_close_active = NULL;
	masil_workspace_close_batch_free(batch);
	masil_workspace_close_start();
}

static void
masil_workspace_close_complete(struct job *job)
{
	struct masil_workspace_close_batch	*batch =
		job_get_data(job);
	char					 reason[64];
	int					 status;

	masil_workspace_close_output(job);
	if (evtimer_initialized(&batch->timeout))
		evtimer_del(&batch->timeout);
	masil_workspace_close_job = NULL;
	status = job_get_status(job);
	if (WIFEXITED(status) && WEXITSTATUS(status) == 0) {
		masil_workspace_close_active = NULL;
		masil_workspace_close_batch_free(batch);
		masil_workspace_close_start();
		return;
	}
	if (batch->attempts < 2) {
		masil_workspace_close_start();
		return;
	}
	if (WIFEXITED(status))
		snprintf(reason, sizeof reason, "exit status %d", WEXITSTATUS(status));
	else if (WIFSIGNALED(status))
		snprintf(reason, sizeof reason, "signal %d", WTERMSIG(status));
	else
		strlcpy(reason, "unknown status", sizeof reason);
	masil_workspace_close_failed(batch, reason);
}

static void
masil_workspace_close_timeout(__unused int fd, __unused short events,
    void *data)
{
	struct masil_workspace_close_batch	*batch = data;
	struct job				*job;

	job = masil_workspace_close_job;
	if (job == NULL || batch != masil_workspace_close_active)
		return;
	masil_workspace_close_job = NULL;
	job_kill_group(job);
	job_free(job);
	if (batch->attempts < 2) {
		masil_workspace_close_start();
		return;
	}
	masil_workspace_close_failed(batch, "timed out after 45 seconds");
}

static void
masil_workspace_close_start(void)
{
	struct masil_workspace_close_batch	*batch;
	struct masil_workspace_close_item	*item;
	const char				*agent;
	char					*argv[6 +
						    MASIL_WORKSPACE_CLOSE_BATCH * 3];
	struct timeval				 timeout = { .tv_sec = 45 };
	u_int					 i;
	int					 argc;

	if (masil_workspace_close_job != NULL)
		return;
	batch = masil_workspace_close_active;
	if (batch == NULL) {
		if (TAILQ_EMPTY(&masil_workspace_close_pending))
			return;
		batch = xcalloc(1, sizeof *batch);
		while (batch->count < MASIL_WORKSPACE_CLOSE_BATCH &&
		    (item = TAILQ_FIRST(&masil_workspace_close_pending)) != NULL) {
			TAILQ_REMOVE(&masil_workspace_close_pending, item, entry);
			batch->kind[batch->count] = item->kind;
			batch->id[batch->count] = item->id;
			batch->sequence[batch->count] = item->sequence;
			batch->count++;
			free(item);
		}
		masil_workspace_close_active = batch;
	}

	agent = masil_workspace_close_agent();
	if (agent == NULL) {
		batch->attempts++;
		if (batch->attempts < 2) {
			masil_workspace_close_start();
			return;
		}
		masil_workspace_close_failed(batch, "agent unavailable");
		return;
	}
	argc = 0;
	argv[argc++] = (char *)agent;
	argv[argc++] = "session";
	argv[argc++] = "record-close";
	argv[argc++] = "--socket";
	argv[argc++] = (char *)socket_path;
	argv[argc++] = (char *)masil_bridge_get_boot_id();
	for (i = 0; i < batch->count; i++) {
		argv[argc++] = batch->kind[i];
		argv[argc++] = batch->id[i];
		argv[argc++] = batch->sequence[i];
	}
	batch->attempts++;
	masil_workspace_close_job = job_run(NULL, argc, argv, NULL, NULL, NULL,
	    masil_workspace_close_output, masil_workspace_close_complete, NULL,
	    batch, JOB_KILLGROUP, -1, -1);
	if (masil_workspace_close_job != NULL) {
		evtimer_set(&batch->timeout, masil_workspace_close_timeout, batch);
		evtimer_add(&batch->timeout, &timeout);
		return;
	}
	if (batch->attempts < 2) {
		masil_workspace_close_start();
		return;
	}
	masil_workspace_close_failed(batch, "could not start");
}

static void
masil_workspace_close_enqueue(const char *kind, char *id)
{
	struct masil_workspace_close_item	*item;
	char					*message;

	if (masil_workspace_exiting || masil_workspace_close_agent() == NULL) {
		free(id);
		return;
	}
	if (masil_workspace_close_sequence == INT64_MAX) {
		xasprintf(&message, "record-close sequence exhausted before %s %s",
		    kind, id);
		masil_workspace_close_diagnostic(message);
		free(message);
		free(id);
		return;
	}
	masil_workspace_close_sequence++;
	item = xcalloc(1, sizeof *item);
	item->kind = xstrdup(kind);
	item->id = id;
	xasprintf(&item->sequence, "%llu",
	    (unsigned long long)masil_workspace_close_sequence);
	TAILQ_INSERT_TAIL(&masil_workspace_close_pending, item, entry);
	masil_workspace_close_start();
}

int
masil_workspace_closes_pending(void)
{
	return (masil_workspace_close_active != NULL ||
	    !TAILQ_EMPTY(&masil_workspace_close_pending));
}

void
masil_workspace_closed(const char *kind, u_int id)
{
	struct window_pane		*wp;
	struct options_entry		*entry;
	char				*token;
	const char			*tag;

	if (strcmp(kind, "pane") == 0)
		xasprintf(&token, "%%%u", id);
	else if (strcmp(kind, "window") == 0)
		xasprintf(&token, "@%u", id);
	else if (strcmp(kind, "session") == 0)
		xasprintf(&token, "$%u", id);
	else
		return;
	masil_workspace_close_enqueue(kind, token);

	/*
	 * A restore pane can close before its helper records which slot it
	 * fills; its creation tag still names the slot.
	 */
	if (strcmp(kind, "pane") != 0 || (wp = window_pane_find_by_id(id)) == NULL)
		return;
	entry = options_get_only(wp->options, "@masil-restore-binding");
	if (entry == NULL || !options_is_string(entry))
		return;
	tag = options_get_string(wp->options, "@masil-restore-binding");
	if (*tag != '\0')
		masil_workspace_close_enqueue("binding", xstrdup(tag));
}

void
masil_workspace_link_closed(u_int session_id, u_int window_id, int index)
{
	char	*token;

	if (index < 0)
		return;
	xasprintf(&token, "$%u:@%u:%d", session_id, window_id, index);
	masil_workspace_close_enqueue("link", token);
}

void
masil_workspace_link_pane_closed(struct winlink *wl, struct window_pane *wp)
{
	char	*token;

	xasprintf(&token, "l%llu:%%%u",
	    (unsigned long long)wl->masil_workspace_id, wp->id);
	masil_workspace_close_enqueue("linkpane", token);
}

void
masil_workspace_window_closed(struct window *w)
{
	struct window_pane	*wp;

	masil_workspace_closed("window", w->id);
	TAILQ_FOREACH(wp, &w->panes, entry)
		masil_workspace_closed("pane", wp->id);
}

void
masil_workspace_session_closed(struct session *s)
{
	struct winlink	*wl, *loop;
	struct window	*w;
	struct window_pane *wp;

	masil_workspace_closed("session", s->id);
	RB_FOREACH(wl, winlinks, &s->windows) {
		w = wl->window;
		TAILQ_FOREACH(wp, &w->panes, entry)
			masil_workspace_link_pane_closed(wl, wp);
		if (TAILQ_FIRST(&w->winlinks) != wl)
			continue;
		TAILQ_FOREACH(loop, &w->winlinks, wentry) {
			if (loop->session != s)
				break;
		}
		if (loop == NULL)
			masil_workspace_window_closed(w);
	}
}

/* masil: only executable regular files are exposed as the layer agent. */
static int
masil_ui_agent_exists(const char *path)
{
	struct stat	 sb;

	return (stat(path, &sb) == 0 && S_ISREG(sb.st_mode) &&
	    access(path, X_OK) == 0);
}

/* Find masil-agent beside the running executable. */
static char *
masil_ui_agent_path(void)
{
	char	 exe[PATH_MAX], *slash, *path;
#if defined(__APPLE__)
	if (proc_pidpath(getpid(), exe, sizeof exe) <= 0)
		return (NULL);
#elif defined(__linux__)
	ssize_t	 n;

	n = readlink("/proc/self/exe", exe, sizeof exe - 1);
	if (n <= 0)
		return (NULL);
	exe[n] = '\0';
#else
	return (NULL);
#endif
	slash = strrchr(exe, '/');
	if (slash == NULL)
		return (NULL);
	*slash = '\0';
	xasprintf(&path, "%s/masil-agent", exe);
	if (!masil_ui_agent_exists(path)) {
		free(path);
		return (NULL);
	}
	return (path);
}

/* masil: a PATH-discovered agent is recorded as an absolute executable path. */
static char *
masil_ui_agent_path_from_path(void)
{
	const char	*env;
	char		*copy, *entry, *next, *path;
	char		 resolved[PATH_MAX];

	env = getenv("PATH");
	if (env == NULL)
		return (NULL);
	copy = next = xstrdup(env);
	while ((entry = strsep(&next, ":")) != NULL) {
		if (*entry == '\0')
			entry = ".";
		xasprintf(&path, "%s/masil-agent", entry);
		if (masil_ui_agent_exists(path) &&
		    realpath(path, resolved) != NULL) {
			free(path);
			free(copy);
			return (xstrdup(resolved));
		}
		free(path);
	}
	free(copy);
	return (NULL);
}

/*
 * Saved choices: $XDG_CONFIG_HOME/masil/settings.conf when XDG_CONFIG_HOME is
 * absolute, else ~/.config/masil/settings.conf. masil-agent uses the same rule.
 */
static char *
masil_ui_settings_path(void)
{
	const char	*xdg, *home;
	char		*path;

	xdg = getenv("XDG_CONFIG_HOME");
	if (xdg != NULL && *xdg == '/')
		xasprintf(&path, "%s/masil/settings.conf", xdg);
	else if ((home = find_home()) != NULL)
		xasprintf(&path, "%s/.config/masil/settings.conf", home);
	else
		return (NULL);
	return (path);
}

/*
 * Check whether plugins.toml exists and configures a non-builtin active_theme.
 * Matches agent/src/plugin/manifest.rs config_root() so masil-ui-layer.conf
 * skips spawning /bin/sh + masil-agent when no plugin theme is active while
 * staying live across later theme changes and settings resets.
 */
int
masil_ui_has_plugin_theme(void)
{
	const char	*xdg, *home;
	char		 path[PATH_MAX], *buf, *line, *nl, *p, *val, *end;
	struct stat	 sb;
	int		 fd, n, found = 0;
	size_t		 cap = 65536, len = 0, vlen;
	ssize_t		 nr;

	xdg = getenv("XDG_CONFIG_HOME");
	if (xdg != NULL && *xdg != '\0')
		n = snprintf(path, sizeof path, "%s/masil/plugins.toml", xdg);
	else {
		home = getenv("HOME");
		if (home == NULL || *home == '\0')
			home = find_home();
		if (home == NULL)
			return (0);
		n = snprintf(path, sizeof path, "%s/.config/masil/plugins.toml",
		    home);
	}
	if (n < 0 || (size_t)n >= sizeof path)
		return (0);

	fd = open(path, O_RDONLY | O_CLOEXEC | O_NONBLOCK);
	if (fd == -1)
		return (0);
	if (fstat(fd, &sb) != 0 || !S_ISREG(sb.st_mode) || sb.st_size <= 0) {
		close(fd);
		return (0);
	}
	if ((size_t)sb.st_size < cap)
		cap = (size_t)sb.st_size;
	buf = xmalloc(cap + 1);
	while (len < cap) {
		nr = read(fd, buf + len, cap - len);
		if (nr > 0) {
			len += (size_t)nr;
			continue;
		}
		if (nr < 0 && errno == EINTR)
			continue;
		break;
	}
	close(fd);
	buf[len] = '\0';

	for (line = buf; line != NULL && *line != '\0'; line = nl) {
		nl = strchr(line, '\n');
		if (nl != NULL)
			*nl++ = '\0';
		p = line;
		while (*p == ' ' || *p == '\t' || *p == '\r')
			p++;
		if (*p == '\0' || *p == '#')
			continue;
		if (*p == '[')
			break; /* top-level TOML keys precede any [table] */
		if (strncmp(p, "active_theme", 12) != 0)
			continue;
		p += 12;
		while (*p == ' ' || *p == '\t')
			p++;
		if (*p != '=')
			continue;
		p++;
		while (*p == ' ' || *p == '\t')
			p++;
		if (*p != '"' && *p != '\'')
			continue;
		end = strchr(p + 1, *p);
		if (end == NULL)
			continue;
		val = p + 1;
		vlen = (size_t)(end - val);
		if (vlen == 0)
			continue;
		if ((vlen == 4 && memcmp(val, "dark", 4) == 0) ||
		    (vlen == 5 && memcmp(val, "light", 5) == 0) ||
		    (vlen == 6 && memcmp(val, "system", 6) == 0) ||
		    (vlen == 8 && memcmp(val, "terminal", 8) == 0))
			continue;
		found = 1;
		break;
	}
	free(buf);
	return (found);
}

/* Queue the saved choices and the layer ahead of the configuration files. */
void
masil_ui_load(struct client *c, int flags)
{
	char	*agent, *settings;

	if (!masil_ui_enabled)
		return;

	agent = masil_ui_agent_path();
	if (agent == NULL)
		agent = masil_ui_agent_path_from_path();
	/* masil: a missing agent is explicit rather than shell-resolved later. */
	options_set_string(global_s_options, "@masil-agent", 0, "%s",
	    agent != NULL ? agent : "");
	free(agent);

	settings = masil_ui_settings_path();
	if (settings != NULL) {
		load_cfg(settings, c, NULL, NULL, flags|CMD_PARSE_QUIET, NULL);
		free(settings);
	}
	load_cfg_from_buffer(masil_ui_layer, strlen(masil_ui_layer),
	    "masil-ui-layer", c, NULL, NULL, flags, NULL);
}

/*
 * Masil: -U on new-session, new-window and new-pane tags the created pane
 * with the workspace restore slot it belongs to. The tag is set in the same
 * command that creates the pane, so a helper that dies after asking for the
 * pane still leaves a pane it can recognise later.
 */
int
masil_restore_binding_check(struct cmdq_item *item, struct args *args)
{
	const char	*tag, *cp;

	if ((tag = args_get(args, 'U')) == NULL)
		return (0);
	if (*tag == '\0' || strlen(tag) > MASIL_RESTORE_BINDING_MAX)
		goto invalid;
	for (cp = tag; *cp != '\0'; cp++) {
		if (!isalnum((u_char)*cp) && *cp != '.' && *cp != '_' &&
		    *cp != '-')
			goto invalid;
	}
	return (0);

invalid:
	cmdq_error(item, "invalid restore binding");
	return (-1);
}

void
masil_restore_binding_apply(struct args *args, struct window_pane *wp)
{
	const char	*tag;

	if ((tag = args_get(args, 'U')) != NULL && wp != NULL)
		options_set_string(wp->options, "@masil-restore-binding", 0,
		    "%s", tag);
}
