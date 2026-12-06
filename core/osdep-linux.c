/* $OpenBSD$ */

/*
 * Copyright (c) 2009 Nicholas Marriott <nicholas.marriott@gmail.com>
 *
 * Permission to use, copy, modify, and distribute this software for any
 * purpose with or without fee is hereby granted, provided that the above
 * copyright notice and this permission notice appear in all copies.
 *
 * THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
 * WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
 * MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
 * ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
 * WHATSOEVER RESULTING FROM LOSS OF MIND, USE, DATA OR PROFITS, WHETHER
 * IN AN ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING
 * OUT OF OR IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
 */

#include <sys/types.h>
#include <sys/stat.h>
#include <sys/param.h>

#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "tmux.h"

char *
osdep_get_name(int fd, __unused char *tty)
{
	char	 path[64], stack[256], *buf = NULL;
	ssize_t	 n;
	size_t	 len = 0, cap = 0;
	int	 cfd;
	pid_t	 pgrp;
	char	*nul;

	if ((pgrp = tcgetpgrp(fd)) == -1)
		return (NULL);

	snprintf(path, sizeof path, "/proc/%lld/cmdline", (long long) pgrp);
	if ((cfd = open(path, O_RDONLY|O_CLOEXEC)) == -1)
		return (NULL);

	for (;;) {
		n = read(cfd, stack, sizeof stack);
		if (n == -1 && errno == EINTR)
			continue;
		if (n <= 0)
			break;
		nul = memchr(stack, '\0', (size_t)n);
		if (nul != NULL) {
			n = nul - stack;
			if (buf == NULL) {
				close(cfd);
				return (n == 0 ? NULL : xstrndup(stack, (size_t)n));
			}
			if (len + (size_t)n + 1 > cap) {
				cap = len + (size_t)n + 1;
				buf = xrealloc(buf, cap);
			}
			memcpy(buf + len, stack, (size_t)n);
			len += (size_t)n;
			buf[len] = '\0';
			close(cfd);
			return (buf);
		}
		if (len + (size_t)n + 1 > cap) {
			cap = cap == 0 ? 512 : cap * 2;
			while (cap < len + (size_t)n + 1)
				cap *= 2;
			buf = xrealloc(buf, cap);
		}
		memcpy(buf + len, stack, (size_t)n);
		len += (size_t)n;
	}
	close(cfd);
	if (buf != NULL)
		buf[len] = '\0';
	return (buf);
}

char *
osdep_get_cwd(int fd)
{
	static char	 target[MAXPATHLEN + 1];
	char		 path[64];
	pid_t		 pgrp, sid;
	ssize_t		 n;

	if ((pgrp = tcgetpgrp(fd)) == -1)
		return (NULL);

	snprintf(path, sizeof path, "/proc/%lld/cwd", (long long) pgrp);
	n = readlink(path, target, MAXPATHLEN);

	if (n == -1 && ioctl(fd, TIOCGSID, &sid) != -1) {
		snprintf(path, sizeof path, "/proc/%lld/cwd", (long long) sid);
		n = readlink(path, target, MAXPATHLEN);
	}

	if (n > 0) {
		target[n] = '\0';
		return (target);
	}
	return (NULL);
}

struct event_base *
osdep_event_init(void)
{
	struct event_base	*base;

	/* On Linux, epoll doesn't work on /dev/null (yes, really). */
	setenv("EVENT_NOEPOLL", "1", 1);

	base = event_init();
	unsetenv("EVENT_NOEPOLL");
	return (base);
}
