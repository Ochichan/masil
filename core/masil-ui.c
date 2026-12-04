/*
 * masil UI layer: saved choices and the built-in layer, loaded before the user
 * configuration files when masil is started without -f.
 */

#include <sys/types.h>
#include <sys/stat.h>

#include <errno.h>
#include <fcntl.h>
#include <limits.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#ifdef __APPLE__
#include <libproc.h>
#endif

#include "tmux.h"

static const char masil_ui_layer[] =
#include "masil-ui-layer.h"
;

/* Cleared by -f; the layer and saved choices are then not loaded. */
int	masil_ui_enabled = 1;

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
