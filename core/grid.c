/* $OpenBSD: grid.c,v 1.158 2026/09/01 12:49:49 nicm Exp $ */

/*
 * Copyright (c) 2008 Nicholas Marriott <nicholas.marriott@gmail.com>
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

#ifdef __APPLE__
#include <assert.h>
#endif
#include <stdlib.h>
#include <string.h>

#include "tmux.h"

/*
 * Grid data. This is the basic data structure that represents what is shown on
 * screen.
 *
 * A grid is a grid of cells (struct grid_cell). Lines are not allocated until
 * cells in that line are written to. The grid is split into history and
 * viewable data with the history starting at row (line) 0 and extending to
 * (hsize - 1); from hsize to hsize + (sy - 1) is the viewable data. All
 * functions in this file work on absolute coordinates, grid-view.c has
 * functions which work on the screen data.
 */

/* Default grid cell data. */
const struct grid_cell grid_default_cell = {
	{ { ' ' }, 0, 1, 1 }, 0, 0, 8, 8, 8, 0
};

/*
 * Padding grid cell data. Padding cells are the only zero width cell that
 * appears in the grid - because of this, they are always extended cells.
 */
static const struct grid_cell grid_padding_cell = {
	{ { '!' }, 0, 0, 0 }, 0, GRID_FLAG_PADDING, 8, 8, 8, 0
};

/* Cleared grid cell data. */
static const struct grid_cell grid_cleared_cell = {
	{ { ' ' }, 0, 1, 1 }, 0, GRID_FLAG_CLEARED, 8, 8, 8, 0
};
static const struct grid_cell_entry grid_cleared_entry = {
	{ .data = { 0, 8, 8, ' ' } }, GRID_FLAG_CLEARED
};

#ifdef __APPLE__
void
grid_check_is_clear(struct grid *gd)
{
	struct grid_line	*gl;
	u_int			 yy, ny;

	assert(gd != NULL);

	if (gd->sy == 0) {
		assert(gd->linedata == NULL);
		return;
	}

	assert(gd->linedata != NULL);

	ny = gd->hsize + gd->sy;
	for (yy = 0; yy < ny; yy++) {
		gl = &gd->linedata[yy];

		assert(gl->celldata == NULL);
		assert(gl->cellused == 0);
		assert(gl->cellsize == 0);
		assert(gl->extddata == NULL);
		assert(gl->extdsize == 0);
		assert(gl->flags == 0);
		assert(gl->time == 0);
	}
}
#else
void
grid_check_is_clear(__unused struct grid *gd)
{
}
#endif

/*
 * Reference-counted slab for immutable packed history lines.
 * Lines enter history in chronological order, so slabs drain cleanly in FIFO
 * order when history is trimmed, avoiding heap fragmentation and per-line
 * allocator overhead.
 */
#define GRID_SLAB_DATA_SIZE (65536 - 16)

struct grid_slab {
	u_int	refcnt;
	u_int	used;
	u_int	cap;
	u_int	pad;
	u_char	data[];
};

#define GRID_PACK_PLAIN_ASCII	1
#define GRID_PACK_STYLED_ASCII	2
#define GRID_PACK_UTF8		3

#define GRID_PACK_FLAG_FULL_STYLE 0x1

#define GRID_UTF8_OP_STYLE	0x01
#define GRID_UTF8_OP_RAW	0x02
#define GRID_UTF8_OP_3B_W1	0x03

struct grid_packed_style_compact {
	int	fg;
	int	bg;
	u_short	attr;
	u_char	flags;
	u_char	pad;
};

struct grid_packed_style_full {
	int	fg;
	int	bg;
	int	us;
	u_int	link;
	u_short	attr;
	u_char	flags;
	u_char	pad;
};

#define GRID_STYLE_COMPACT_SIZE	(sizeof(struct grid_packed_style_compact))
#define GRID_STYLE_FULL_SIZE	(sizeof(struct grid_packed_style_full))

static inline u_int
grid_extd_cap(u_int n)
{
	if (n == 0)
		return (0);
	if (n <= 16)
		return (16);
	if (n > (1u << 31))
		return (n);
	return (1u << (32 - __builtin_clz(n - 1)));
}

static inline void
grid_slab_unref(struct grid_slab *slab)
{
	if (slab == NULL)
		return;
	if (--slab->refcnt == 0)
		free(slab);
}

static inline void
grid_slab_unref_grid(struct grid *gd, struct grid_slab *slab)
{
	if (slab == NULL)
		return;
	if (--slab->refcnt == 0) {
		if (gd != NULL && gd->spare_slab == NULL &&
		    slab->cap == GRID_SLAB_DATA_SIZE)
			gd->spare_slab = slab;
		else
			free(slab);
	}
}

static u_char *
grid_slab_alloc(struct grid *gd, size_t size, struct grid_slab **out_slab)
{
	struct grid_slab	*slab = gd->active_slab;
	u_char			*ptr;

	if (size > 32768)
		return (NULL);

	if (slab == NULL || slab->cap - slab->used < size) {
		if (size <= GRID_SLAB_DATA_SIZE && gd->spare_slab != NULL) {
			slab = gd->spare_slab;
			gd->spare_slab = NULL;
			slab->refcnt = 1; /* owned by gd->active_slab */
			slab->used = 0;
		} else {
			size_t cap = GRID_SLAB_DATA_SIZE;
			if (size > cap)
				cap = size;
			slab = xmalloc(sizeof *slab + cap);
			slab->refcnt = 1; /* owned by gd->active_slab */
			slab->used = 0;
			slab->cap = (u_int)cap;
			slab->pad = 0;
		}
		grid_slab_unref_grid(gd, gd->active_slab);
		gd->active_slab = slab;
	}

	ptr = slab->data + slab->used;
	slab->used += (u_int)size;
	slab->refcnt++; /* owned by the grid_line */
	*out_slab = slab;
	return (ptr);
}

static inline void
grid_load_packed_style(const u_char *table, u_int idx, int full_style,
    struct grid_packed_style_full *out)
{
	if (full_style) {
		memcpy(out, table + idx * GRID_STYLE_FULL_SIZE,
		    GRID_STYLE_FULL_SIZE);
	} else {
		struct grid_packed_style_compact c;
		memcpy(&c, table + idx * GRID_STYLE_COMPACT_SIZE,
		    GRID_STYLE_COMPACT_SIZE);
		out->fg = c.fg;
		out->bg = c.bg;
		out->us = 8;
		out->link = 0;
		out->attr = c.attr;
		out->flags = c.flags;
		out->pad = 0;
	}
}

static inline void
grid_apply_packed_style(struct grid_cell *gc,
    const struct grid_packed_style_full *st)
{
	gc->flags = st->flags;
	gc->attr = st->attr;
	gc->fg = st->fg;
	gc->bg = st->bg;
	gc->us = st->us;
	gc->link = st->link;
}

static inline void
grid_recycle_celldata(struct grid *gd, struct grid_cell_entry *celldata,
    u_int cellsize)
{
	if (celldata == NULL)
		return;
	if (gd != NULL && cellsize <= 512) {
		free(gd->spare_celldata);
		gd->spare_celldata = celldata;
		gd->spare_cellsize = cellsize;
	} else
		free(celldata);
}

/*
 * Allocate cells for an empty line, reusing the spare buffer when it holds at
 * least *sx cells and no more than a full row; *sx becomes the size used. A
 * smaller request would grow to the full row as the line fills, so taking the
 * spare skips that realloc and the free of the unused spare.
 */
static struct grid_cell_entry *
grid_take_spare_celldata(struct grid *gd, u_int *sx)
{
	struct grid_cell_entry	*celldata;

	if (gd->spare_celldata != NULL && gd->spare_cellsize >= *sx &&
	    gd->spare_cellsize <= (*sx > gd->sx ? *sx : gd->sx)) {
		celldata = gd->spare_celldata;
		*sx = gd->spare_cellsize;
		gd->spare_celldata = NULL;
		gd->spare_cellsize = 0;
		return (celldata);
	}
	return (xreallocarray(NULL, *sx, sizeof *celldata));
}

static inline void
grid_recycle_extddata(struct grid *gd, struct grid_extd_entry *extddata,
    u_int extdsize)
{
	u_int cap;

	if (extddata == NULL)
		return;
	cap = grid_extd_cap(extdsize);
	if (gd != NULL && cap != 0 && cap <= 256) {
		free(gd->spare_extddata);
		gd->spare_extddata = extddata;
		gd->spare_extdcap = cap;
	} else
		free(extddata);
}

static void
grid_ensure_extd(struct grid *gd, struct grid_line *gl, u_int new_size)
{
	u_int	old_cap = grid_extd_cap(gl->extdsize);
	u_int	new_cap = grid_extd_cap(new_size);

	if (new_cap == old_cap)
		return;
	if (old_cap == 0 && gd != NULL && gd->spare_extddata != NULL &&
	    gd->spare_extdcap == new_cap) {
		gl->extddata = gd->spare_extddata;
		gd->spare_extddata = NULL;
		gd->spare_extdcap = 0;
		return;
	}
	gl->extddata = xreallocarray(gl->extddata, new_cap,
	    sizeof *gl->extddata);
}

static void
grid_ensure_lines(struct grid *gd, u_int needed)
{
	u_int	new_cap, limit_cap;

	if (needed <= gd->lcap)
		return;
	new_cap = gd->lcap ? gd->lcap * 2 : 64;
	if (new_cap < needed)
		new_cap = needed;
	if (gd->hlimit != 0) {
		limit_cap = gd->hlimit + gd->sy + 64;
		if (limit_cap >= needed && new_cap > limit_cap)
			new_cap = limit_cap;
	}
	gd->linedata = xreallocarray(gd->linedata, new_cap,
	    sizeof *gd->linedata);
	gd->lcap = new_cap;
}

static void	grid_unpack_line(struct grid_line *);
static void	grid_get_cell_packed(const struct grid_line *, u_int,
		    struct grid_cell *);

/* Store cell in entry. */
static void
grid_store_cell(struct grid_cell_entry *gce, const struct grid_cell *gc,
    u_char c)
{
	gce->flags = (gc->flags & ~GRID_FLAG_CLEARED);

	gce->data.fg = gc->fg & 0xff;
	if (gc->fg & COLOUR_FLAG_256)
		gce->flags |= GRID_FLAG_FG256;

	gce->data.bg = gc->bg & 0xff;
	if (gc->bg & COLOUR_FLAG_256)
		gce->flags |= GRID_FLAG_BG256;

	gce->data.attr = gc->attr;
	gce->data.data = c;
}

/* Check if a cell should be an extended cell. */
static int
grid_need_extended_cell(const struct grid_cell_entry *gce,
    const struct grid_cell *gc)
{
	if (gce->flags & GRID_FLAG_EXTENDED)
		return (1);
	if (gc->attr > 0xff)
		return (1);
	if (gc->data.size > 1 || gc->data.width > 1)
		return (1);
	if ((gc->fg & (COLOUR_FLAG_RGB|COLOUR_FLAG_THEME)) ||
	    (gc->bg & (COLOUR_FLAG_RGB|COLOUR_FLAG_THEME)))
		return (1);
	if (gc->us != 8) /* only supports 256 or RGB */
		return (1);
	if (gc->link != 0)
		return (1);
	if (gc->flags & GRID_FLAG_TAB)
		return (1);
	return (0);
}

/* Get an extended cell. */
static void
grid_get_extended_cell(struct grid *gd, struct grid_line *gl,
    struct grid_cell_entry *gce, int flags)
{
	u_int at = gl->extdsize + 1;

	grid_ensure_extd(gd, gl, at);
	gl->extdsize = at;

	gce->offset = at - 1;
	gce->flags = (flags | GRID_FLAG_EXTENDED);
}

/* Set cell as extended. */
static struct grid_extd_entry *
grid_extended_cell(struct grid *gd, struct grid_line *gl,
    struct grid_cell_entry *gce, const struct grid_cell *gc)
{
	struct grid_extd_entry	*gee;
	int			 flags = (gc->flags & ~GRID_FLAG_CLEARED);
	utf8_char		 uc;

	if (~gce->flags & GRID_FLAG_EXTENDED)
		grid_get_extended_cell(gd, gl, gce, flags);
	else if (gce->offset >= gl->extdsize)
		fatalx("offset too big");
	gl->flags |= GRID_LINE_EXTENDED;
	if (gc->link != 0)
		gl->flags |= GRID_LINE_HYPERLINK;

	if (gc->flags & GRID_FLAG_TAB)
		uc = gc->data.width;
	else
		utf8_from_data(&gc->data, &uc);

	gee = &gl->extddata[gce->offset];
	gee->data = uc;
	gee->attr = gc->attr;
	gee->flags = flags;
	gee->fg = gc->fg;
	gee->bg = gc->bg;
	gee->us = gc->us;
	gee->link = gc->link;
	return (gee);
}

/* Free up unused extended cells on an unpacked line. */
static void
grid_compact_line_unpacked(struct grid_line *gl)
{
	int			 new_extdsize = 0;
	int			 dense = 1;
	struct grid_extd_entry	*new_extddata;
	struct grid_cell_entry	*gce;
	struct grid_extd_entry	*gee;
	u_int			 px, idx, cap;

	if ((gl->flags & GRID_LINE_PACKED) || gl->extdsize == 0)
		return;

	for (px = 0; px < gl->cellsize; px++) {
		gce = &gl->celldata[px];
		if (gce->flags & GRID_FLAG_EXTENDED) {
			if (gce->offset != (u_int)new_extdsize)
				dense = 0;
			new_extdsize++;
		}
	}
	if (dense && (u_int)new_extdsize == gl->extdsize)
		return;

	if (new_extdsize == 0) {
		free(gl->extddata);
		gl->extddata = NULL;
		gl->extdsize = 0;
		return;
	}
	cap = grid_extd_cap((u_int)new_extdsize);
	new_extddata = xreallocarray(NULL, cap, sizeof *gl->extddata);

	idx = 0;
	for (px = 0; px < gl->cellsize; px++) {
		gce = &gl->celldata[px];
		if (gce->flags & GRID_FLAG_EXTENDED) {
			gee = &gl->extddata[gce->offset];
			memcpy(&new_extddata[idx], gee, sizeof *gee);
			gce->offset = idx++;
		}
	}

	free(gl->extddata);
	gl->extddata = new_extddata;
	gl->extdsize = new_extdsize;
}

static inline int
grid_find_or_add_style(struct grid_packed_style_full *styles, u_int *nstyles,
    int *last_idx, int *has_full, const struct grid_packed_style_full *st)
{
	u_int	i;

	if (*last_idx >= 0) {
		struct grid_packed_style_full *l = &styles[*last_idx];
		if (l->fg == st->fg && l->bg == st->bg && l->attr == st->attr &&
		    l->flags == st->flags && l->us == st->us &&
		    l->link == st->link)
			return (*last_idx);
	}
	for (i = 0; i < *nstyles; i++) {
		struct grid_packed_style_full *l = &styles[i];
		if (l->fg == st->fg && l->bg == st->bg && l->attr == st->attr &&
		    l->flags == st->flags && l->us == st->us &&
		    l->link == st->link) {
			*last_idx = (int)i;
			return ((int)i);
		}
	}
	if (*nstyles >= 255)
		return (-1);
	if (st->us != 8 || st->link != 0)
		*has_full = 1;
	styles[*nstyles] = *st;
	*last_idx = (int)(*nstyles);
	return ((int)(*nstyles)++);
}

static inline void
grid_extract_entry_style(const struct grid_line *gl,
    const struct grid_cell_entry *gce, struct grid_packed_style_full *st,
    int *is_extd, struct grid_extd_entry *gee_out)
{
	if (gce->flags & GRID_FLAG_EXTENDED) {
		*is_extd = 1;
		if (gce->offset < gl->extdsize) {
			*gee_out = gl->extddata[gce->offset];
			st->fg = gee_out->fg;
			st->bg = gee_out->bg;
			st->us = gee_out->us;
			st->link = gee_out->link;
			st->attr = gee_out->attr;
			st->flags = gee_out->flags &
			    ~(GRID_FLAG_EXTENDED|GRID_FLAG_FG256|
			    GRID_FLAG_BG256);
			st->pad = 0;
		} else {
			memset(gee_out, 0, sizeof *gee_out);
			gee_out->data = utf8_build_one(' ');
			st->fg = 8;
			st->bg = 8;
			st->us = 8;
			st->link = 0;
			st->attr = 0;
			st->flags = 0;
			st->pad = 0;
		}
		return;
	}
	*is_extd = 0;
	st->flags = gce->flags &
	    ~(GRID_FLAG_EXTENDED|GRID_FLAG_FG256|GRID_FLAG_BG256);
	st->attr = gce->data.attr;
	st->fg = gce->data.fg;
	if (gce->flags & GRID_FLAG_FG256)
		st->fg |= COLOUR_FLAG_256;
	st->bg = gce->data.bg;
	if (gce->flags & GRID_FLAG_BG256)
		st->bg |= COLOUR_FLAG_256;
	st->us = 8;
	st->link = 0;
	st->pad = 0;
}

/* Pack an immutable history line into the grid's compact slab. */
static void
grid_pack_line(struct grid *gd, struct grid_line *gl)
{
	u_int				 store_n, px, nstyles = 0, i;
	int				 all_plain = 1;
	int				 last_style = -1, has_full = 0;
	struct grid_cell_entry		*gce;
	struct grid_slab		*slab;
	u_char				*dst;
	u_short				 sn;

	if ((gl->flags & (GRID_LINE_PACKED|GRID_LINE_DEAD)) ||
	    gl->cellsize == 0)
		return;

	/* Fast path: line marked as 100% plain unstyled ASCII. */
	if ((gl->flags & GRID_LINE_PLAIN_ASCII) && gl->extdsize == 0) {
		store_n = gl->cellused;
		size_t total = 3 + store_n;
		dst = grid_slab_alloc(gd, total, &slab);
		if (dst == NULL)
			return;
		dst[0] = GRID_PACK_PLAIN_ASCII;
		sn = (u_short)store_n;
		memcpy(dst + 1, &sn, sizeof sn);
		for (px = 0; px < store_n; px++)
			dst[3 + px] = gl->celldata[px].data.data;
		grid_recycle_celldata(gd, gl->celldata, gl->cellsize);
		grid_recycle_extddata(gd, gl->extddata, gl->extdsize);
		gl->celldata = (struct grid_cell_entry *)dst;
		gl->extddata = (struct grid_extd_entry *)slab;
		gl->extdsize = (u_int)total;
		gl->flags = (gl->flags & ~GRID_LINE_PLAIN_ASCII) |
		    GRID_LINE_PACKED;
		return;
	}

	/* Trim trailing default cleared entries (reconstructed on read). */
	store_n = gl->cellsize;
	while (store_n > 0) {
		gce = &gl->celldata[store_n - 1];
		if ((gce->flags & GRID_FLAG_EXTENDED) ||
		    gce->flags != GRID_FLAG_CLEARED ||
		    gce->data.attr != 0 ||
		    gce->data.fg != 8 ||
		    gce->data.bg != 8 ||
		    gce->data.data != ' ')
			break;
		store_n--;
	}

	/* Fast path: plain unstyled ASCII (1 byte/cell) in a single pass. */
	if (gl->extdsize == 0) {
		if (store_n <= 512) {
			u_char plain_buf[512];
			for (px = 0; px < store_n; px++) {
				gce = &gl->celldata[px];
				if (gce->flags != 0 || gce->data.attr != 0 ||
				    gce->data.fg != 8 || gce->data.bg != 8) {
					all_plain = 0;
					break;
				}
				plain_buf[px] = gce->data.data;
			}
			if (all_plain) {
				size_t total = 3 + store_n;
				dst = grid_slab_alloc(gd, total, &slab);
				if (dst == NULL)
					return;
				dst[0] = GRID_PACK_PLAIN_ASCII;
				sn = (u_short)store_n;
				memcpy(dst + 1, &sn, sizeof sn);
				if (store_n != 0)
					memcpy(dst + 3, plain_buf, store_n);
				grid_recycle_celldata(gd, gl->celldata,
				    gl->cellsize);
				grid_recycle_extddata(gd, gl->extddata,
				    gl->extdsize);
				gl->celldata = (struct grid_cell_entry *)dst;
				gl->extddata = (struct grid_extd_entry *)slab;
				gl->extdsize = (u_int)total;
				gl->flags |= GRID_LINE_PACKED;
				return;
			}
		} else {
			for (px = 0; px < store_n; px++) {
				gce = &gl->celldata[px];
				if (gce->flags != 0 || gce->data.attr != 0 ||
				    gce->data.fg != 8 || gce->data.bg != 8) {
					all_plain = 0;
					break;
				}
			}
			if (all_plain) {
				size_t total = 3 + store_n;
				dst = grid_slab_alloc(gd, total, &slab);
				if (dst == NULL)
					return;
				dst[0] = GRID_PACK_PLAIN_ASCII;
				sn = (u_short)store_n;
				memcpy(dst + 1, &sn, sizeof sn);
				for (px = 0; px < store_n; px++)
					dst[3 + px] =
					    gl->celldata[px].data.data;
				grid_recycle_celldata(gd, gl->celldata,
				    gl->cellsize);
				grid_recycle_extddata(gd, gl->extddata,
				    gl->extdsize);
				gl->celldata = (struct grid_cell_entry *)dst;
				gl->extddata = (struct grid_extd_entry *)slab;
				gl->extdsize = (u_int)total;
				gl->flags |= GRID_LINE_PACKED;
				return;
			}
		}
	}

	if (store_n > 512) {
		grid_compact_line_unpacked(gl);
		return;
	}

	/*
	 * Single-pass fused encoder: optimistically builds GRID_PACK_STYLED_ASCII
	 * (RLE runs + flat ASCII chars), switching seamlessly in-place to
	 * GRID_PACK_UTF8 stream encoding on the first non-ASCII/wide/tab cell.
	 */
	struct grid_packed_style_full	styles[255];
	u_char				runs[1024]; /* up to 512 runs * 2 bytes */
	u_char				ascii_chars[512];
	u_char				stream[4096]; /* max 512 * 7 = 3584 */
	u_char				*sp = stream;
	u_short				nruns = 0;
	int				in_utf8 = 0;
	int				cur_run_sidx = -1;
	u_int				cur_run_len = 0;
	u_char				cur_stream_style = 0;
	struct grid_packed_style_full	st, last_st;
	int				have_last_st = 0;
	struct grid_extd_entry		gee;
	int				is_extd;
	const utf8_char			pad_uc = ((utf8_char)1 << 29) | '!';

	for (px = 0; px < store_n; px++) {
		int sidx;
		gce = &gl->celldata[px];
		grid_extract_entry_style(gl, gce, &st, &is_extd, &gee);
		if (have_last_st && st.fg == last_st.fg && st.bg == last_st.bg &&
		    st.attr == last_st.attr && st.flags == last_st.flags &&
		    st.us == last_st.us && st.link == last_st.link) {
			sidx = last_style;
		} else {
			sidx = grid_find_or_add_style(styles, &nstyles,
			    &last_style, &has_full, &st);
			if (sidx < 0) {
				grid_compact_line_unpacked(gl);
				return;
			}
			last_st = st;
			have_last_st = 1;
		}

		if (!in_utf8) {
			u_char	ch;
			int	cell_is_ascii = 0;

			if (!is_extd &&
			    !(st.flags & (GRID_FLAG_TAB|GRID_FLAG_PADDING))) {
				ch = gce->data.data;
				cell_is_ascii = 1;
			} else if (is_extd && !(st.flags &
			    (GRID_FLAG_TAB|GRID_FLAG_PADDING))) {
				u_int sz = (gee.data >> 24) & 0x1f;
				u_int w = (gee.data >> 29) - 1;
				if (sz == 1 && w == 1) {
					ch = (u_char)(gee.data & 0xff);
					cell_is_ascii = 1;
				}
			}

			if (cell_is_ascii) {
				ascii_chars[px] = ch;
				if (cur_run_sidx == sidx && cur_run_len < 255) {
					cur_run_len++;
				} else {
					if (cur_run_len != 0) {
						runs[nruns * 2] =
						    (u_char)cur_run_sidx;
						runs[nruns * 2 + 1] =
						    (u_char)cur_run_len;
						nruns++;
					}
					cur_run_sidx = sidx;
					cur_run_len = 1;
				}
				continue;
			}

			/* Flush ASCII prefix into UTF-8 stream and switch mode. */
			if (cur_run_len != 0) {
				runs[nruns * 2] = (u_char)cur_run_sidx;
				runs[nruns * 2 + 1] = (u_char)cur_run_len;
				nruns++;
				cur_run_len = 0;
			}
			u_int apos = 0, r;
			for (r = 0; r < nruns; r++) {
				u_char	rs = runs[r * 2];
				u_int	rl = runs[r * 2 + 1], k;
				if (rs != cur_stream_style) {
					cur_stream_style = rs;
					*sp++ = GRID_UTF8_OP_STYLE;
					*sp++ = cur_stream_style;
				}
				for (k = 0; k < rl; k++) {
					u_char ac = ascii_chars[apos++];
					if (ac >= 0x20 && ac <= 0x7e) {
						*sp++ = ac;
					} else {
						utf8_char uc =
						    utf8_build_one(ac);
						*sp++ = GRID_UTF8_OP_RAW;
						memcpy(sp, &uc, sizeof uc);
						sp += sizeof uc;
					}
				}
			}
			in_utf8 = 1;
		}

		if ((u_char)sidx != cur_stream_style) {
			cur_stream_style = (u_char)sidx;
			*sp++ = GRID_UTF8_OP_STYLE;
			*sp++ = cur_stream_style;
		}
		if (!is_extd) {
			u_char ch = gce->data.data;
			if (ch >= 0x20 && ch <= 0x7e) {
				*sp++ = ch;
			} else {
				utf8_char uc = utf8_build_one(ch);
				*sp++ = GRID_UTF8_OP_RAW;
				memcpy(sp, &uc, sizeof uc);
				sp += sizeof uc;
			}
			continue;
		}

		utf8_char uc = gee.data;
		if (!(st.flags & (GRID_FLAG_TAB|GRID_FLAG_PADDING))) {
			u_int sz = (uc >> 24) & 0x1f;
			u_int w = (uc >> 29) - 1;
			u_char b0 = (u_char)(uc & 0xff);

			if (sz == 1 && w == 1 && b0 >= 0x20 && b0 <= 0x7e) {
				*sp++ = b0;
				continue;
			}
			if (sz == 2 && w == 1 && b0 >= 0xc2 && b0 <= 0xdf) {
				*sp++ = b0;
				*sp++ = (u_char)((uc >> 8) & 0xff);
				continue;
			}
			if (sz == 3 && w == 1) {
				*sp++ = GRID_UTF8_OP_3B_W1;
				*sp++ = b0;
				*sp++ = (u_char)((uc >> 8) & 0xff);
				*sp++ = (u_char)((uc >> 16) & 0xff);
				continue;
			}
			if (sz == 3 && w == 2 && b0 >= 0xe0 && b0 <= 0xef &&
			    px + 1 < store_n) {
				struct grid_cell_entry *ngce =
				    &gl->celldata[px + 1];
				if ((ngce->flags & GRID_FLAG_EXTENDED) &&
				    ngce->offset < gl->extdsize) {
					struct grid_extd_entry *ngee =
					    &gl->extddata[ngce->offset];
					if (ngee->flags == GRID_FLAG_PADDING &&
					    ngee->attr == 0 && ngee->fg == 8 &&
					    ngee->us == 8 && ngee->link == 0 &&
					    ngee->bg == st.bg &&
					    ngee->data == pad_uc) {
						*sp++ = b0;
						*sp++ = (u_char)((uc >> 8) &
						    0xff);
						*sp++ = (u_char)((uc >> 16) &
						    0xff);
						px++;
						continue;
					}
				}
			}
		}

		*sp++ = GRID_UTF8_OP_RAW;
		memcpy(sp, &uc, sizeof uc);
		sp += sizeof uc;
	}

	size_t st_sz = has_full ? GRID_STYLE_FULL_SIZE : GRID_STYLE_COMPACT_SIZE;

	if (!in_utf8) {
		if (cur_run_len != 0) {
			runs[nruns * 2] = (u_char)cur_run_sidx;
			runs[nruns * 2 + 1] = (u_char)cur_run_len;
			nruns++;
		}

		size_t total = 5 + nstyles * st_sz + 2 + nruns * 2 + store_n;
		dst = grid_slab_alloc(gd, total, &slab);
		if (dst == NULL) {
			grid_compact_line_unpacked(gl);
			return;
		}
		u_char *p = dst;
		*p++ = GRID_PACK_STYLED_ASCII;
		*p++ = has_full ? GRID_PACK_FLAG_FULL_STYLE : 0;
		sn = (u_short)store_n;
		memcpy(p, &sn, sizeof sn);
		p += 2;
		*p++ = (u_char)nstyles;
		for (i = 0; i < nstyles; i++) {
			if (has_full) {
				memcpy(p, &styles[i], GRID_STYLE_FULL_SIZE);
				p += GRID_STYLE_FULL_SIZE;
			} else {
				struct grid_packed_style_compact c;
				c.fg = styles[i].fg;
				c.bg = styles[i].bg;
				c.attr = styles[i].attr;
				c.flags = styles[i].flags;
				c.pad = 0;
				memcpy(p, &c, GRID_STYLE_COMPACT_SIZE);
				p += GRID_STYLE_COMPACT_SIZE;
			}
		}
		memcpy(p, &nruns, sizeof nruns);
		p += 2;
		memcpy(p, runs, nruns * 2);
		p += nruns * 2;
		memcpy(p, ascii_chars, store_n);

		grid_recycle_celldata(gd, gl->celldata, gl->cellsize);
		grid_recycle_extddata(gd, gl->extddata, gl->extdsize);
		gl->celldata = (struct grid_cell_entry *)dst;
		gl->extddata = (struct grid_extd_entry *)slab;
		gl->extdsize = (u_int)total;
		gl->flags |= GRID_LINE_PACKED;
		return;
	}

	size_t stream_len = (size_t)(sp - stream);
	size_t total = 5 + nstyles * st_sz + stream_len;
	dst = grid_slab_alloc(gd, total, &slab);
	if (dst == NULL) {
		grid_compact_line_unpacked(gl);
		return;
	}
	u_char *p = dst;
	*p++ = GRID_PACK_UTF8;
	*p++ = has_full ? GRID_PACK_FLAG_FULL_STYLE : 0;
	sn = (u_short)store_n;
	memcpy(p, &sn, sizeof sn);
	p += 2;
	*p++ = (u_char)nstyles;
	for (i = 0; i < nstyles; i++) {
		if (has_full) {
			memcpy(p, &styles[i], GRID_STYLE_FULL_SIZE);
			p += GRID_STYLE_FULL_SIZE;
		} else {
			struct grid_packed_style_compact c;
			c.fg = styles[i].fg;
			c.bg = styles[i].bg;
			c.attr = styles[i].attr;
			c.flags = styles[i].flags;
			c.pad = 0;
			memcpy(p, &c, GRID_STYLE_COMPACT_SIZE);
			p += GRID_STYLE_COMPACT_SIZE;
		}
	}
	memcpy(p, stream, stream_len);

	grid_recycle_celldata(gd, gl->celldata, gl->cellsize);
	grid_recycle_extddata(gd, gl->extddata, gl->extdsize);
	gl->celldata = (struct grid_cell_entry *)dst;
	gl->extddata = (struct grid_extd_entry *)slab;
	gl->extdsize = (u_int)total;
	gl->flags |= GRID_LINE_PACKED;
}

/* Read one cell from a packed line. */
static void
grid_get_cell_packed(const struct grid_line *gl, u_int px, struct grid_cell *gc)
{
	const u_char			*p = (const u_char *)gl->celldata;
	u_char				 tag = p[0];
	u_short				 store_n;
	struct grid_packed_style_full	 st;
	int				 full_style;
	u_int				 nstyles, st_sz;

	if (tag == GRID_PACK_PLAIN_ASCII) {
		memcpy(&store_n, p + 1, sizeof store_n);
		if (px >= store_n) {
			memcpy(gc, &grid_cleared_cell, sizeof *gc);
			return;
		}
		gc->flags = 0;
		gc->attr = 0;
		gc->fg = 8;
		gc->bg = 8;
		gc->us = 8;
		gc->link = 0;
		utf8_set(&gc->data, p[3 + px]);
		return;
	}

	full_style = (p[1] & GRID_PACK_FLAG_FULL_STYLE) != 0;
	memcpy(&store_n, p + 2, sizeof store_n);
	if (px >= store_n) {
		memcpy(gc, &grid_cleared_cell, sizeof *gc);
		return;
	}
	nstyles = p[4];
	st_sz = full_style ? GRID_STYLE_FULL_SIZE : GRID_STYLE_COMPACT_SIZE;
	const u_char *styles = p + 5;
	const u_char *body = styles + nstyles * st_sz;

	if (tag == GRID_PACK_STYLED_ASCII) {
		u_short		 nruns;
		const u_char	*runs, *chars;
		u_int		 col = 0, r;

		memcpy(&nruns, body, sizeof nruns);
		runs = body + 2;
		chars = runs + nruns * 2;
		for (r = 0; r < nruns; r++) {
			u_int rlen = runs[r * 2 + 1];
			if (px < col + rlen) {
				grid_load_packed_style(styles, runs[r * 2],
				    full_style, &st);
				grid_apply_packed_style(gc, &st);
				utf8_set(&gc->data, chars[px]);
				return;
			}
			col += rlen;
		}
		memcpy(gc, &grid_cleared_cell, sizeof *gc);
		return;
	}

	/* GRID_PACK_UTF8 */
	u_int	 col = 0;
	u_char	 cur_style = 0;
	const u_char *sp = body;

	while (col <= px && col < store_n) {
		u_char op = *sp++;
		if (op == GRID_UTF8_OP_STYLE) {
			cur_style = *sp++;
			continue;
		}
		if (op == GRID_UTF8_OP_RAW) {
			utf8_char uc;
			memcpy(&uc, sp, sizeof uc);
			sp += sizeof uc;
			if (col == px) {
				grid_load_packed_style(styles, cur_style,
				    full_style, &st);
				grid_apply_packed_style(gc, &st);
				if (gc->flags & GRID_FLAG_TAB)
					grid_set_tab(gc, uc);
				else
					utf8_to_data(uc, &gc->data);
				return;
			}
			col++;
			continue;
		}
		if (op == GRID_UTF8_OP_3B_W1) {
			if (col == px) {
				grid_load_packed_style(styles, cur_style,
				    full_style, &st);
				grid_apply_packed_style(gc, &st);
				memset(&gc->data, 0, sizeof gc->data);
				gc->data.data[0] = sp[0];
				gc->data.data[1] = sp[1];
				gc->data.data[2] = sp[2];
				gc->data.size = gc->data.have = 3;
				gc->data.width = 1;
				return;
			}
			sp += 3;
			col++;
			continue;
		}
		if (op >= 0x20 && op <= 0x7e) {
			if (col == px) {
				grid_load_packed_style(styles, cur_style,
				    full_style, &st);
				grid_apply_packed_style(gc, &st);
				utf8_set(&gc->data, op);
				return;
			}
			col++;
			continue;
		}
		if (op >= 0xc2 && op <= 0xdf) {
			if (col == px) {
				grid_load_packed_style(styles, cur_style,
				    full_style, &st);
				grid_apply_packed_style(gc, &st);
				memset(&gc->data, 0, sizeof gc->data);
				gc->data.data[0] = op;
				gc->data.data[1] = sp[0];
				gc->data.size = gc->data.have = 2;
				gc->data.width = 1;
				return;
			}
			sp += 1;
			col++;
			continue;
		}
		if (op >= 0xe0 && op <= 0xef) {
			if (col == px) {
				grid_load_packed_style(styles, cur_style,
				    full_style, &st);
				grid_apply_packed_style(gc, &st);
				memset(&gc->data, 0, sizeof gc->data);
				gc->data.data[0] = op;
				gc->data.data[1] = sp[0];
				gc->data.data[2] = sp[1];
				gc->data.size = gc->data.have = 3;
				gc->data.width = 2;
				return;
			}
			if (col + 1 == px) {
				grid_load_packed_style(styles, cur_style,
				    full_style, &st);
				memcpy(gc, &grid_padding_cell, sizeof *gc);
				gc->bg = st.bg;
				return;
			}
			sp += 2;
			col += 2;
			continue;
		}
		break;
	}
	memcpy(gc, &grid_cleared_cell, sizeof *gc);
}

/* Unpack a packed history line back into mutable celldata/extddata arrays. */
static void
grid_unpack_line(struct grid_line *gl)
{
	struct grid_slab	*slab;
	struct grid_cell_entry	*cells;
	struct grid_cell	 gc;
	u_int			 px, cellsize;
	struct grid_line	 old;

	if (~gl->flags & GRID_LINE_PACKED)
		return;

	old = *gl;
	slab = (struct grid_slab *)old.extddata;
	cellsize = old.cellsize;

	gl->flags &= ~GRID_LINE_PACKED;
	gl->extddata = NULL;
	gl->extdsize = 0;

	if (cellsize == 0) {
		gl->celldata = NULL;
		grid_slab_unref(slab);
		return;
	}

	cells = xreallocarray(NULL, cellsize, sizeof *cells);
	gl->celldata = cells;

	for (px = 0; px < cellsize; px++) {
		grid_get_cell_packed(&old, px, &gc);
		if (gc.flags == GRID_FLAG_CLEARED && gc.attr == 0 &&
		    gc.fg == 8 && gc.bg == 8 && gc.us == 8 && gc.link == 0 &&
		    gc.data.size == 1 && gc.data.width == 1 &&
		    gc.data.data[0] == ' ') {
			cells[px] = grid_cleared_entry;
			continue;
		}
		cells[px] = grid_cleared_entry;
		if (grid_need_extended_cell(&cells[px], &gc)) {
			struct grid_extd_entry *gee =
			    grid_extended_cell(NULL, gl, &cells[px], &gc);
			if (gc.flags & GRID_FLAG_CLEARED)
				gee->flags |= GRID_FLAG_CLEARED;
		} else {
			grid_store_cell(&cells[px], &gc, gc.data.data[0]);
			if (gc.flags & GRID_FLAG_CLEARED)
				cells[px].flags |= GRID_FLAG_CLEARED;
		}
	}

	grid_slab_unref(slab);
}

/* Public helper for storage byte count of one line. */
size_t
grid_line_storage_bytes(const struct grid_line *gl)
{
	if (gl->flags & GRID_LINE_PACKED)
		return (gl->extdsize);
	return (gl->cellsize * sizeof *gl->celldata +
	    gl->extdsize * sizeof *gl->extddata);
}

/* Get line data. */
struct grid_line *
grid_get_line(struct grid *gd, u_int line)
{
	return (&gd->linedata[line]);
}

/* Get line time. */
time_t
grid_line_time(const struct grid_line *gl)
{
	if (gl->time == 0)
		return (0);
	return (start_time.tv_sec + gl->time - 1);
}

/* Set line time. */
static void
grid_line_set_time(struct grid_line *gl)
{
	if (current_time == 0)
		gl->time = 0;
	else
		gl->time = current_time - start_time.tv_sec + 1;
}

/* Adjust number of lines. */
void
grid_adjust_lines(struct grid *gd, u_int lines)
{
	gd->linedata = xreallocarray(gd->linedata, lines, sizeof *gd->linedata);
	gd->lcap = lines;
}

/* Copy default into a cell. */
static void
grid_clear_cell(struct grid *gd, u_int px, u_int py, u_int bg, int moved)
{
	struct grid_line	*gl = &gd->linedata[py];
	struct grid_cell_entry	*gce = &gl->celldata[px];
	struct grid_extd_entry	*gee;
	u_int			 old_offset = gce->offset;
	int			 had_extd = (gce->flags & GRID_FLAG_EXTENDED);

	memcpy(gce, &grid_cleared_entry, sizeof *gce);
	if (!moved && had_extd && old_offset < gl->extdsize) {
		gl->flags &= ~GRID_LINE_PLAIN_ASCII;
		gce->flags |= GRID_FLAG_EXTENDED;
		gce->offset = old_offset;
		gee = grid_extended_cell(gd, gl, gce, &grid_cleared_cell);
		if (bg != 8)
			gee->bg = bg;
	} else if (bg != 8) {
		gl->flags &= ~GRID_LINE_PLAIN_ASCII;
		if (bg & (COLOUR_FLAG_RGB|COLOUR_FLAG_THEME)) {
			grid_get_extended_cell(gd, gl, gce, gce->flags);
			gee = grid_extended_cell(gd, gl, gce,
			    &grid_cleared_cell);
			gee->bg = bg;
		} else {
			if (bg & COLOUR_FLAG_256)
				gce->flags |= GRID_FLAG_BG256;
			gce->data.bg = bg;
		}
	} else if (px < gl->cellused)
		gl->flags &= ~GRID_LINE_PLAIN_ASCII;
}

/* Check grid y position. */
static int
grid_check_y(struct grid *gd, const char *from, u_int py)
{
	if (py >= gd->hsize + gd->sy) {
		log_debug("%s: y out of range: %u", from, py);
		return (-1);
	}
	return (0);
}

/* Check if two styles are (visibly) the same. */
int
grid_cells_look_equal(const struct grid_cell *gc1, const struct grid_cell *gc2)
{
	int flags1 = gc1->flags, flags2 = gc2->flags;

	if (gc1->fg != gc2->fg || gc1->bg != gc2->bg)
		return (0);
	if (gc1->attr != gc2->attr)
		return (0);
	if ((flags1 & ~GRID_FLAG_CLEARED) != (flags2 & ~GRID_FLAG_CLEARED))
		return (0);
	if (gc1->link != gc2->link)
		return (0);
	return (1);
}

/* Compare grid cells. Return 1 if equal, 0 if not. */
int
grid_cells_equal(const struct grid_cell *gc1, const struct grid_cell *gc2)
{
	if (!grid_cells_look_equal(gc1, gc2))
		return (0);
	if (gc1->data.width != gc2->data.width)
		return (0);
	if (gc1->data.size != gc2->data.size)
		return (0);
	return (memcmp(gc1->data.data, gc2->data.data, gc1->data.size) == 0);
}

/* Set grid cell to a tab. */
void
grid_set_tab(struct grid_cell *gc, u_int width)
{
	memset(gc->data.data, 0, sizeof gc->data.data);
	gc->flags |= GRID_FLAG_TAB;
	gc->flags &= ~GRID_FLAG_PADDING;
	gc->data.width = gc->data.size = gc->data.have = width;
	memset(gc->data.data, ' ', gc->data.size);
}

/* Free one line. */
static void
grid_free_line(struct grid *gd, u_int py)
{
	struct grid_line	*gl = &gd->linedata[py];

	if (gl->flags & GRID_LINE_PACKED) {
		grid_slab_unref_grid(gd, (struct grid_slab *)gl->extddata);
		memset(gl, 0, sizeof *gl);
		return;
	}

#ifdef __APPLE__
	assert(gl->cellused <= gl->cellsize);
	assert(gl->extdsize == 0 || gl->extddata != NULL);
	assert(gl->cellsize == 0 || gl->celldata != NULL);
#endif

	grid_recycle_celldata(gd, gl->celldata, gl->cellsize);
	grid_recycle_extddata(gd, gl->extddata, gl->extdsize);
	memset(gl, 0, sizeof *gl);
}

/* Free several lines. */
void
grid_free_lines(struct grid *gd, u_int py, u_int ny)
{
	u_int	yy;

	for (yy = py; yy < py + ny; yy++)
		grid_free_line(gd, yy);
}

/* Create a new grid. */
struct grid *
grid_create(u_int sx, u_int sy, u_int hlimit)
{
	struct grid	*gd;

	gd = xcalloc(1, sizeof *gd);
	gd->sx = sx;
	gd->sy = sy;

	if (hlimit != 0)
		gd->flags = GRID_HISTORY;
	gd->hlimit = hlimit;

	if (gd->sy != 0) {
		gd->linedata = xcalloc(gd->sy, sizeof *gd->linedata);
		gd->lcap = gd->sy;
	}

#ifdef __APPLE__
	assert(gd->hsize == 0);
#endif
	grid_check_is_clear(gd);
	return (gd);
}

/* Destroy grid. */
void
grid_destroy(struct grid *gd)
{
	grid_free_lines(gd, 0, gd->hsize + gd->sy);
	grid_slab_unref(gd->active_slab);
	free(gd->spare_slab);
	free(gd->spare_celldata);
	free(gd->spare_extddata);
	free(gd->linedata);
	free(gd);
}

/* Compare grids. */
int
grid_compare(struct grid *ga, struct grid *gb)
{
	struct grid_line	*gla, *glb;
	struct grid_cell	 gca, gcb;
	u_int			 xx, yy;

	if (ga->sx != gb->sx || ga->sy != gb->sy)
		return (1);

	for (yy = 0; yy < ga->sy; yy++) {
		gla = &ga->linedata[yy];
		glb = &gb->linedata[yy];
		if (gla->cellsize != glb->cellsize)
			return (1);
		for (xx = 0; xx < gla->cellsize; xx++) {
			grid_get_cell(ga, xx, yy, &gca);
			grid_get_cell(gb, xx, yy, &gcb);
			if (!grid_cells_equal(&gca, &gcb))
				return (1);
		}
	}

	return (0);
}

/* Trim lines from the history. */
static void
grid_trim_history(struct grid *gd, u_int ny)
{
	u_int	remaining;

	grid_free_lines(gd, 0, ny);
	remaining = gd->hsize + gd->sy - ny;
	memmove(&gd->linedata[0], &gd->linedata[ny],
	    remaining * (sizeof *gd->linedata));
	memset(&gd->linedata[remaining], 0, ny * (sizeof *gd->linedata));
}

/*
 * Collect lines from the history if at the limit. Free the top (oldest) 10%
 * and shift up.
 */
void
grid_collect_history(struct grid *gd, int all)
{
	u_int	ny;

	if (gd->hsize == 0 || gd->hsize < gd->hlimit)
		return;

	if (all)
		ny = gd->hsize - gd->hlimit;
	else
		ny = gd->hlimit / 10;
	if (ny < 1)
		ny = 1;
	if (ny > gd->hsize)
		ny = gd->hsize;

	/*
	 * Free the lines from 0 to ny then move the remaining lines over
	 * them.
	 */
	grid_trim_history(gd, ny);

	gd->hsize -= ny;
	gd->scroll_collected += ny;
	if (gd->hscrolled > gd->hsize)
		gd->hscrolled = gd->hsize;
}

/* Remove lines from the bottom of the history. */
void
grid_remove_history(struct grid *gd, u_int ny)
{
	u_int	yy, start;

	if (ny > gd->hsize)
		return;
	start = gd->hsize + gd->sy - ny;
	for (yy = 0; yy < ny; yy++)
		grid_free_line(gd, start + yy);
	memset(&gd->linedata[start], 0, ny * sizeof *gd->linedata);
	gd->hsize -= ny;
}

/*
 * Scroll the entire visible screen, moving one line into the history. Just
 * allocate a new line at the bottom and move the history size indicator.
 */
void
grid_scroll_history(struct grid *gd, u_int bg)
{
	u_int	yy;

	yy = gd->hsize + gd->sy;
	grid_ensure_lines(gd, yy + 1);
	grid_empty_line(gd, yy, bg);

	gd->hscrolled++;
	grid_pack_line(gd, &gd->linedata[gd->hsize]);
	grid_line_set_time(&gd->linedata[gd->hsize]);
	gd->hsize++;
	gd->scroll_added++;
}

/* Clear the history. */
void
grid_clear_history(struct grid *gd)
{
	grid_trim_history(gd, gd->hsize);
	grid_slab_unref(gd->active_slab);
	gd->active_slab = NULL;
	free(gd->spare_slab);
	gd->spare_slab = NULL;

	gd->hscrolled = 0;
	gd->hsize = 0;
	gd->scroll_generation++;

	gd->linedata = xreallocarray(gd->linedata, gd->sy,
	    sizeof *gd->linedata);
	gd->lcap = gd->sy;
}

/* Scroll a region up, moving the top line into the history. */
void
grid_scroll_history_region(struct grid *gd, u_int upper, u_int lower, u_int bg)
{
	struct grid_line	*gl_history, *gl_upper;
	u_int			 yy;

	/* Create a space for a new line. */
	yy = gd->hsize + gd->sy;
	grid_ensure_lines(gd, yy + 1);

	/* Move the entire screen down to free a space for this line. */
	gl_history = &gd->linedata[gd->hsize];
	memmove(gl_history + 1, gl_history, gd->sy * sizeof *gl_history);

	/* Adjust the region and find its start and end. */
	upper++;
	gl_upper = &gd->linedata[upper];
	lower++;

	/* Move the line into the history. */
	memcpy(gl_history, gl_upper, sizeof *gl_history);
	grid_pack_line(gd, gl_history);
	grid_line_set_time(gl_history);

	/* Then move the region up and clear the bottom line. */
	memmove(gl_upper, gl_upper + 1, (lower - upper) * sizeof *gl_upper);
	grid_empty_line(gd, lower, bg);

	/* Move the history offset down over the line. */
	gd->hscrolled++;
	gd->hsize++;
	gd->scroll_added++;
}

/* Expand line to fit to cell. */
static void
grid_expand_line(struct grid *gd, u_int py, u_int sx, u_int bg)
{
	struct grid_line	*gl;
	u_int			 xx;

	gl = &gd->linedata[py];
	if (gl->flags & GRID_LINE_PACKED)
		grid_unpack_line(gl);
	if (sx <= gl->cellsize)
		return;

	if (sx < gd->sx / 4)
		sx = gd->sx / 4;
	else if (sx < gd->sx / 2)
		sx = gd->sx / 2;
	else if (gd->sx > sx)
		sx = gd->sx;

	if (gl->celldata == NULL)
		gl->celldata = grid_take_spare_celldata(gd, &sx);
	else {
		gl->celldata = xreallocarray(gl->celldata, sx,
		    sizeof *gl->celldata);
	}
	if (bg == 8) {
		for (xx = gl->cellsize; xx < sx; xx++)
			gl->celldata[xx] = grid_cleared_entry;
	} else {
		memset(gl->celldata + gl->cellsize, 0,
		    (sx - gl->cellsize) * sizeof *gl->celldata);
		for (xx = gl->cellsize; xx < sx; xx++)
			grid_clear_cell(gd, xx, py, bg, 0);
	}
	gl->cellsize = sx;
}

/* Empty a line and set background colour if needed. */
void
grid_empty_line(struct grid *gd, u_int py, u_int bg)
{
	memset(&gd->linedata[py], 0, sizeof gd->linedata[py]);
	if (!COLOUR_DEFAULT(bg))
		grid_expand_line(gd, py, gd->sx, bg);
}

/* Peek at grid line. */
const struct grid_line *
grid_peek_line(struct grid *gd, u_int py)
{
	if (grid_check_y(gd, __func__, py) != 0)
		return (NULL);
	return (&gd->linedata[py]);
}

/* Get cell from line. */
static void
grid_get_cell1(const struct grid_line *gl, u_int px, struct grid_cell *gc)
{
	struct grid_cell_entry	*gce;
	struct grid_extd_entry	*gee;

	if (gl->flags & GRID_LINE_PACKED) {
		grid_get_cell_packed(gl, px, gc);
		return;
	}

	gce = &gl->celldata[px];
	if (gce->flags & GRID_FLAG_EXTENDED) {
		if (gce->offset >= gl->extdsize)
			memcpy(gc, &grid_default_cell, sizeof *gc);
		else {
			gee = &gl->extddata[gce->offset];
			gc->flags = gee->flags;
			gc->attr = gee->attr;
			gc->fg = gee->fg;
			gc->bg = gee->bg;
			gc->us = gee->us;
			gc->link = gee->link;

			if (gc->flags & GRID_FLAG_TAB)
				grid_set_tab(gc, gee->data);
			else
				utf8_to_data(gee->data, &gc->data);
		}
		return;
	}

	gc->flags = gce->flags & ~(GRID_FLAG_FG256|GRID_FLAG_BG256);
	gc->attr = gce->data.attr;
	gc->fg = gce->data.fg;
	if (gce->flags & GRID_FLAG_FG256)
		gc->fg |= COLOUR_FLAG_256;
	gc->bg = gce->data.bg;
	if (gce->flags & GRID_FLAG_BG256)
		gc->bg |= COLOUR_FLAG_256;
	gc->us = 8;
	utf8_set(&gc->data, gce->data.data);
	gc->link = 0;
}

/* Public helper: get cell from a grid_line pointer (handles packed lines). */
void
grid_get_line_cell(const struct grid_line *gl, u_int px, struct grid_cell *gc)
{
	if (px >= gl->cellsize)
		memcpy(gc, &grid_default_cell, sizeof *gc);
	else
		grid_get_cell1(gl, px, gc);
}

/* Get cell for reading. */
void
grid_get_cell(struct grid *gd, u_int px, u_int py, struct grid_cell *gc)
{
	if (grid_check_y(gd, __func__, py) != 0 ||
	    px >= gd->linedata[py].cellsize)
		memcpy(gc, &grid_default_cell, sizeof *gc);
	else
		grid_get_cell1(&gd->linedata[py], px, gc);
}

/* Set cell at position. */
void
grid_set_cell(struct grid *gd, u_int px, u_int py, const struct grid_cell *gc)
{
	struct grid_line	*gl;
	struct grid_cell_entry	*gce;

	if (grid_check_y(gd, __func__, py) != 0)
		return;

	grid_expand_line(gd, py, px + 1, 8);

	gl = &gd->linedata[py];
	gl->flags &= ~GRID_LINE_PLAIN_ASCII;
	if (px + 1 > gl->cellused)
		gl->cellused = px + 1;

	gce = &gl->celldata[px];
	if (grid_need_extended_cell(gce, gc))
		grid_extended_cell(gd, gl, gce, gc);
	else
		grid_store_cell(gce, gc, gc->data.data[0]);
}

/* Set padding at position. */
void
grid_set_padding(struct grid *gd, u_int px, u_int py, int bg)
{
	struct grid_cell	gc;

	memcpy(&gc, &grid_padding_cell, sizeof gc);
	gc.bg = bg;
	grid_set_cell(gd, px, py, &gc);
}

/* Set cells at position. */
void
grid_set_cells(struct grid *gd, u_int px, u_int py, const struct grid_cell *gc,
    const char *s, size_t slen)
{
	struct grid_line	*gl;
	struct grid_cell_entry	*gce, entry;
	struct grid_extd_entry	*gee, extd_tpl;
	u_int			 i, at, needed;

	if (grid_check_y(gd, __func__, py) != 0)
		return;

	int plain_style = ((gc->flags & ~GRID_FLAG_CLEARED) == 0 &&
	    gc->attr == 0 && gc->fg == 8 && gc->bg == 8 && gc->us == 8 &&
	    gc->link == 0);

	gl = &gd->linedata[py];
	if (gl->celldata == NULL && px == 0 && slen > 0 &&
	    !grid_need_extended_cell(&grid_cleared_entry, gc)) {
		/* Avoid pre-filling cells that we are about to overwrite. */
		u_int sx = (u_int)slen;
		if (sx < gd->sx / 4)
			sx = gd->sx / 4;
		else if (sx < gd->sx / 2)
			sx = gd->sx / 2;
		else if (gd->sx > sx)
			sx = gd->sx;
		gl->celldata = grid_take_spare_celldata(gd, &sx);
		for (i = (u_int)slen; i < sx; i++)
			gl->celldata[i] = grid_cleared_entry;
		gl->cellsize = sx;
		if (plain_style)
			gl->flags |= GRID_LINE_PLAIN_ASCII;
	} else {
		grid_expand_line(gd, py, px + slen, 8);
		gl = &gd->linedata[py];
		if (!plain_style || px > gl->cellused)
			gl->flags &= ~GRID_LINE_PLAIN_ASCII;
	}

	gl = &gd->linedata[py];
	if (px + slen > gl->cellused)
		gl->cellused = px + slen;

	/* Reserve new extended cells once for the whole collected run. */
	if (grid_need_extended_cell(&grid_cleared_entry, gc)) {
		needed = 0;
		for (i = 0; i < slen; i++) {
			if (~gl->celldata[px + i].flags & GRID_FLAG_EXTENDED)
				needed++;
		}
		if (needed != 0) {
			at = gl->extdsize;
			if (needed > UINT_MAX - at)
				fatalx("too many extended cells");
			grid_ensure_extd(gd, gl, at + needed);
			gl->extdsize = at + needed;
			for (i = 0; i < slen; i++) {
				gce = &gl->celldata[px + i];
				if (~gce->flags & GRID_FLAG_EXTENDED) {
					gce->offset = at++;
					gce->flags =
					    (gc->flags & ~GRID_FLAG_CLEARED) |
					    GRID_FLAG_EXTENDED;
				}
			}
		}
		gl->flags |= GRID_LINE_EXTENDED;
		if (gc->link != 0)
			gl->flags |= GRID_LINE_HYPERLINK;

		extd_tpl.attr = gc->attr;
		extd_tpl.flags = (gc->flags & ~GRID_FLAG_CLEARED);
		extd_tpl.fg = gc->fg;
		extd_tpl.bg = gc->bg;
		extd_tpl.us = gc->us;
		extd_tpl.link = gc->link;
		for (i = 0; i < slen; i++) {
			gce = &gl->celldata[px + i];
			gee = &gl->extddata[gce->offset];
			extd_tpl.data = utf8_build_one((u_char)s[i]);
			*gee = extd_tpl;
		}
		return;
	} else if (gl->extdsize == 0) {
		/* All cells in this run share one compact style. */
		grid_store_cell(&entry, gc, 0);
		for (i = 0; i < slen; i++) {
			entry.data.data = s[i];
			gl->celldata[px + i] = entry;
		}
		return;
	}

	for (i = 0; i < slen; i++) {
		gce = &gl->celldata[px + i];
		if (grid_need_extended_cell(gce, gc)) {
			gee = grid_extended_cell(gd, gl, gce, gc);
			gee->data = utf8_build_one((u_char)s[i]);
		} else
			grid_store_cell(gce, gc, s[i]);
	}
}

/*
 * Fast-path writer for a contiguous run of mixed printable ASCII and valid
 * non-combining 2/3/4-byte UTF-8 characters onto a single grid line (stopping
 * at line end, overwrite of an existing extended cell, control/combining/
 * modifier/regional-indicator codepoint). Borrows gd->spare_extddata directly
 * to avoid per-line realloc churn. Returns bytes consumed from buf.
 */
size_t
grid_set_utf8_run(struct grid *gd, u_int *cxp, u_int py,
    const struct grid_cell *gc, const u_char *buf, size_t len,
    struct utf8_data *last_out, int *need_wrap)
{
	struct grid_line	*gl;
	struct grid_cell_entry	 ascii_entry;
	struct grid_extd_entry	 extd_tpl, pad_tpl;
	u_int			 cx = *cxp, sx = gd->sx, extd_cap;
	size_t			 off = 0;
	u_char			 last_bytes[4] = { 0, 0, 0, 0 };
	u_char			 last_sz = 0, last_w = 0;
	u_char			 cflags = (gc->flags & ~GRID_FLAG_CLEARED);
	int			 need_extd_style;
	int			 wrote_extd = 0;
	const utf8_char		 pad_uc = ((utf8_char)1 << 29) | '!';

	*need_wrap = 0;
	if (grid_check_y(gd, __func__, py) != 0 || cx > sx || sx == 0)
		return (0);

	gl = &gd->linedata[py];
	if (gl->flags & GRID_LINE_PACKED)
		grid_unpack_line(gl);

	/*
	 * Do not overwrite existing wide/extended cells on this line; let the
	 * slow path handle partial-character overwrite cleanly.
	 */
	if (gl->flags & GRID_LINE_EXTENDED) {
		if (cx < gl->cellused)
			return (0);
		if (cx < gl->cellsize &&
		    (gl->celldata[cx].flags & GRID_FLAG_EXTENDED))
			return (0);
	}

	/* If previous cell could end with ZWJ or be multi-codepoint, bail out. */
	if (cx > 0 && cx - 1 < gl->cellsize) {
		struct grid_cell_entry *prev = &gl->celldata[cx - 1];
		if ((prev->flags & GRID_FLAG_PADDING) && cx > 1)
			prev = &gl->celldata[cx - 2];
		if ((prev->flags & GRID_FLAG_EXTENDED) &&
		    prev->offset < gl->extdsize) {
			utf8_char puc = gl->extddata[prev->offset].data;
			if (((puc >> 24) & 0x1f) > 3 ||
			    (puc & 0xffffff) == 0x8d80e2)
				return (0);
		}
	}

	need_extd_style = grid_need_extended_cell(&grid_cleared_entry, gc);
	if (!need_extd_style)
		grid_store_cell(&ascii_entry, gc, 0);

	extd_tpl.attr = gc->attr;
	extd_tpl.flags = cflags;
	extd_tpl.fg = gc->fg;
	extd_tpl.bg = gc->bg;
	extd_tpl.us = gc->us;
	extd_tpl.link = gc->link;

	pad_tpl.data = pad_uc;
	pad_tpl.attr = 0;
	pad_tpl.flags = GRID_FLAG_PADDING;
	pad_tpl.fg = 8;
	pad_tpl.bg = gc->bg;
	pad_tpl.us = 8;
	pad_tpl.link = 0;

	extd_cap = grid_extd_cap(gl->extdsize);

	while (off < len) {
		u_char	b0 = buf[off], b1, b2 = 0, b3 = 0;
		u_int	seqlen;
		wchar_t	wc;
		int	w;
		utf8_char uc;

		if (b0 >= 0x20 && b0 <= 0x7e) {
			if (off == 0 || cx >= sx)
				break;
			if (gl->cellsize < cx + 1) {
				grid_expand_line(gd, py, cx + 1, 8);
				gl = &gd->linedata[py];
			}
			if (!need_extd_style) {
				ascii_entry.data.data = b0;
				gl->celldata[cx] = ascii_entry;
			} else {
				u_int at = gl->extdsize;
				if (at + 1 > extd_cap) {
					if (extd_cap == 0 &&
					    gd->spare_extddata != NULL &&
					    gd->spare_extdcap >= 1) {
						gl->extddata =
						    gd->spare_extddata;
						extd_cap = gd->spare_extdcap;
						gd->spare_extddata = NULL;
						gd->spare_extdcap = 0;
					} else {
						extd_cap =
						    grid_extd_cap(at + 1);
						gl->extddata = xreallocarray(
						    gl->extddata, extd_cap,
						    sizeof *gl->extddata);
					}
				}
				gl->extdsize = at + 1;
				gl->celldata[cx].offset = at;
				gl->celldata[cx].flags =
				    cflags | GRID_FLAG_EXTENDED;
				extd_tpl.data = utf8_build_one(b0);
				gl->extddata[at] = extd_tpl;
				wrote_extd = 1;
			}
			cx++;
			off++;
			last_bytes[0] = b0;
			last_bytes[1] = 0;
			last_bytes[2] = 0;
			last_bytes[3] = 0;
			last_sz = 1;
			last_w = 1;
			continue;
		}

		if (b0 >= 0xe0 && b0 <= 0xef) {
			if (off + 3 > len)
				break;
			b1 = buf[off + 1];
			b2 = buf[off + 2];
			if ((b1 & 0xc0) != 0x80 || (b2 & 0xc0) != 0x80)
				break;
			if ((b0 == 0xe0 && b1 < 0xa0) ||
			    (b0 == 0xed && b1 >= 0xa0))
				break;
			wc = ((wchar_t)(b0 & 0x0f) << 12) |
			    ((wchar_t)(b1 & 0x3f) << 6) | (b2 & 0x3f);
			seqlen = 3;
			/* Inline ultra-hot BMP ranges before general lookup. */
			if (!utf8_width_cache_has_custom &&
			    ((wc >= 0xac00 && wc <= 0xd7a3) ||
			    (wc >= 0x4e00 && wc <= 0x9fff))) {
				w = 2;
			} else if (!utf8_width_cache_has_custom &&
			    wc >= 0x2500 && wc <= 0x257f) {
				w = 1;
			} else {
				if (wc == 0x200d || wc == 0xfe0f ||
				    wc == 0x3164 ||
				    (wc >= 0x1100 && wc <= 0x11ff) ||
				    (wc >= 0xa960 && wc <= 0xa97c) ||
				    (wc >= 0xd7b0 && wc <= 0xd7fb))
					break;
				w = utf8_wcwidth_fast(wc);
				if (w != 1 && w != 2)
					break;
			}
			if ((u_int)w > sx)
				break;
			if (cx + (u_int)w > sx) {
				*need_wrap = 1;
				break;
			}
			uc = (((utf8_char)w + 1) << 29) |
			    ((utf8_char)3 << 24) | (utf8_char)b0 |
			    ((utf8_char)b1 << 8) | ((utf8_char)b2 << 16);
		} else if (b0 >= 0xc2 && b0 <= 0xdf) {
			if (off + 2 > len)
				break;
			b1 = buf[off + 1];
			if ((b1 & 0xc0) != 0x80)
				break;
			wc = ((wchar_t)(b0 & 0x1f) << 6) | (b1 & 0x3f);
			seqlen = 2;
			w = utf8_wcwidth_fast(wc);
			if (w != 1 && w != 2)
				break;
			if ((u_int)w > sx)
				break;
			if (cx + (u_int)w > sx) {
				*need_wrap = 1;
				break;
			}
			uc = (((utf8_char)w + 1) << 29) |
			    ((utf8_char)2 << 24) | (utf8_char)b0 |
			    ((utf8_char)b1 << 8);
		} else if (b0 >= 0xf0 && b0 <= 0xf4) {
			struct utf8_data ud;

			if (off + 4 > len)
				break;
			b1 = buf[off + 1];
			b2 = buf[off + 2];
			b3 = buf[off + 3];
			if ((b1 & 0xc0) != 0x80 || (b2 & 0xc0) != 0x80 ||
			    (b3 & 0xc0) != 0x80)
				break;
			if ((b0 == 0xf0 && b1 < 0x90) ||
			    (b0 == 0xf4 && b1 >= 0x90))
				break;
			wc = ((wchar_t)(b0 & 0x07) << 18) |
			    ((wchar_t)(b1 & 0x3f) << 12) |
			    ((wchar_t)(b2 & 0x3f) << 6) | (b3 & 0x3f);
			/* Let slow path handle flags, skin tones, tags, VS. */
			if ((wc >= 0x1f1e6 && wc <= 0x1f1ff) ||
			    (wc >= 0x1f3fb && wc <= 0x1f3ff) ||
			    wc >= 0xe0000)
				break;
			w = utf8_wcwidth_fast(wc);
			if (w != 1 && w != 2)
				break;
			if ((u_int)w > sx)
				break;
			if (cx + (u_int)w > sx) {
				*need_wrap = 1;
				break;
			}
			seqlen = 4;
			memset(&ud, 0, sizeof ud);
			ud.data[0] = b0;
			ud.data[1] = b1;
			ud.data[2] = b2;
			ud.data[3] = b3;
			ud.size = ud.have = 4;
			ud.width = (u_char)w;
			if (utf8_from_data(&ud, &uc) != UTF8_DONE)
				break;
		} else
			break;

		if (gl->cellsize < cx + (u_int)w) {
			grid_expand_line(gd, py, cx + (u_int)w, 8);
			gl = &gd->linedata[py];
		}

		u_int at = gl->extdsize;
		u_int add = (u_int)w;
		if (at + add > extd_cap) {
			if (extd_cap == 0 && gd->spare_extddata != NULL &&
			    gd->spare_extdcap >= add) {
				gl->extddata = gd->spare_extddata;
				extd_cap = gd->spare_extdcap;
				gd->spare_extddata = NULL;
				gd->spare_extdcap = 0;
			} else {
				extd_cap = grid_extd_cap(at + add);
				gl->extddata = xreallocarray(gl->extddata,
				    extd_cap, sizeof *gl->extddata);
			}
		}
		gl->extdsize = at + add;
		wrote_extd = 1;

		gl->celldata[cx].offset = at;
		gl->celldata[cx].flags = cflags | GRID_FLAG_EXTENDED;
		extd_tpl.data = uc;
		gl->extddata[at] = extd_tpl;

		if (w == 2) {
			gl->celldata[cx + 1].offset = at + 1;
			gl->celldata[cx + 1].flags =
			    GRID_FLAG_PADDING | GRID_FLAG_EXTENDED;
			gl->extddata[at + 1] = pad_tpl;
		}

		cx += (u_int)w;
		off += seqlen;
		last_bytes[0] = b0;
		last_bytes[1] = b1;
		last_bytes[2] = b2;
		last_bytes[3] = b3;
		last_sz = (u_char)seqlen;
		last_w = (u_char)w;
	}

	if (off != 0) {
		/* Keep extddata capacity aligned with grid_extd_cap(extdsize). */
		if (gl->extdsize != 0) {
			u_int exact_cap = grid_extd_cap(gl->extdsize);
			if (extd_cap != exact_cap) {
				gl->extddata = xreallocarray(gl->extddata,
				    exact_cap, sizeof *gl->extddata);
			}
		}
		gl->flags &= ~GRID_LINE_PLAIN_ASCII;
		if (wrote_extd)
			gl->flags |= GRID_LINE_EXTENDED;
		if (gc->link != 0)
			gl->flags |= GRID_LINE_HYPERLINK;
		if (cx > gl->cellused)
			gl->cellused = cx;
		*cxp = cx;
		if (last_out != NULL) {
			memset(last_out, 0, sizeof *last_out);
			last_out->data[0] = last_bytes[0];
			last_out->data[1] = last_bytes[1];
			last_out->data[2] = last_bytes[2];
			last_out->data[3] = last_bytes[3];
			last_out->size = last_out->have = last_sz;
			last_out->width = last_w;
		}
	}
	return (off);
}

/* Clear area. */
void
grid_clear(struct grid *gd, u_int px, u_int py, u_int nx, u_int ny, u_int bg)
{
	struct grid_line	*gl;
	u_int			 xx, yy, ox, sx;

	if (nx == 0 || ny == 0)
		return;

	if (px == 0 && nx == gd->sx) {
		grid_clear_lines(gd, py, ny, bg);
		return;
	}

	if (grid_check_y(gd, __func__, py) != 0)
		return;
	if (grid_check_y(gd, __func__, py + ny - 1) != 0)
		return;

	for (yy = py; yy < py + ny; yy++) {
		gl = &gd->linedata[yy];

		sx = gd->sx;
		if (sx > gl->cellsize)
			sx = gl->cellsize;
		ox = nx;
		if (COLOUR_DEFAULT(bg)) {
			if (px > sx)
				continue;
			if (px + nx > sx)
				ox = sx - px;
		}

		grid_expand_line(gd, yy, px + ox, 8); /* default bg first */
		for (xx = px; xx < px + ox; xx++)
			grid_clear_cell(gd, xx, yy, bg, 0);
	}
}

/* Clear lines. This just frees and truncates the lines. */
void
grid_clear_lines(struct grid *gd, u_int py, u_int ny, u_int bg)
{
	u_int	yy;

	if (ny == 0)
		return;

	if (grid_check_y(gd, __func__, py) != 0)
		return;
	if (grid_check_y(gd, __func__, py + ny - 1) != 0)
		return;

	for (yy = py; yy < py + ny; yy++) {
		grid_free_line(gd, yy);
		grid_empty_line(gd, yy, bg);
	}
	if (py != 0)
		gd->linedata[py - 1].flags &= ~GRID_LINE_WRAPPED;
}

/* Move a group of lines. */
void
grid_move_lines(struct grid *gd, u_int dy, u_int py, u_int ny, u_int bg)
{
	u_int	yy;

	if (ny == 0 || py == dy)
		return;

	if (grid_check_y(gd, __func__, py) != 0)
		return;
	if (grid_check_y(gd, __func__, py + ny - 1) != 0)
		return;
	if (grid_check_y(gd, __func__, dy) != 0)
		return;
	if (grid_check_y(gd, __func__, dy + ny - 1) != 0)
		return;

	/* Free any lines which are being replaced. */
	for (yy = dy; yy < dy + ny; yy++) {
		if (yy >= py && yy < py + ny)
			continue;
		grid_free_line(gd, yy);
	}
	if (dy != 0)
		gd->linedata[dy - 1].flags &= ~GRID_LINE_WRAPPED;

	memmove(&gd->linedata[dy], &gd->linedata[py],
	    ny * (sizeof *gd->linedata));

	/*
	 * Wipe any lines that have been moved (without freeing them - they are
	 * still present).
	 */
	for (yy = py; yy < py + ny; yy++) {
		if (yy < dy || yy >= dy + ny)
			grid_empty_line(gd, yy, bg);
	}
	if (py != 0 && (py < dy || py >= dy + ny))
		gd->linedata[py - 1].flags &= ~GRID_LINE_WRAPPED;
}

/* Move a group of cells. */
void
grid_move_cells(struct grid *gd, u_int dx, u_int px, u_int py, u_int nx,
    u_int bg)
{
	struct grid_line	*gl;
	u_int			 xx;

	if (nx == 0 || px == dx)
		return;

	if (grid_check_y(gd, __func__, py) != 0)
		return;
	gl = &gd->linedata[py];
	gl->flags &= ~GRID_LINE_PLAIN_ASCII;

	grid_expand_line(gd, py, px + nx, 8);
	grid_expand_line(gd, py, dx + nx, 8);
	memmove(&gl->celldata[dx], &gl->celldata[px],
	    nx * sizeof *gl->celldata);
	if (dx + nx > gl->cellused)
		gl->cellused = dx + nx;

	/* Wipe any cells that have been moved. */
	for (xx = px; xx < px + nx; xx++) {
		if (xx >= dx && xx < dx + nx)
			continue;
		grid_clear_cell(gd, xx, py, bg, 1);
	}
}

/* Get ANSI foreground sequence. */
static size_t
grid_string_cells_fg(const struct grid_cell *gc, int *values)
{
	size_t	n;
	u_char	r, g, b;
	int	c;

	n = 0;
	if (gc->fg & COLOUR_FLAG_THEME) {
		c = colour_theme_terminal_colour(gc->fg & 0xff);
		if (c == 8)
			values[n++] = 39;
		else
			values[n++] = c + 30;
	} else if (gc->fg & COLOUR_FLAG_256) {
		values[n++] = 38;
		values[n++] = 5;
		values[n++] = gc->fg & 0xff;
	} else if (gc->fg & COLOUR_FLAG_RGB) {
		values[n++] = 38;
		values[n++] = 2;
		colour_split_rgb(gc->fg, &r, &g, &b);
		values[n++] = r;
		values[n++] = g;
		values[n++] = b;
	} else {
		switch (gc->fg) {
		case 0:
		case 1:
		case 2:
		case 3:
		case 4:
		case 5:
		case 6:
		case 7:
			values[n++] = gc->fg + 30;
			break;
		case 8:
			values[n++] = 39;
			break;
		case 90:
		case 91:
		case 92:
		case 93:
		case 94:
		case 95:
		case 96:
		case 97:
			values[n++] = gc->fg;
			break;
		}
	}
	return (n);
}

/* Get ANSI background sequence. */
static size_t
grid_string_cells_bg(const struct grid_cell *gc, int *values)
{
	size_t	n;
	u_char	r, g, b;
	int	c;

	n = 0;
	if (gc->bg & COLOUR_FLAG_THEME) {
		c = colour_theme_terminal_colour(gc->bg & 0xff);
		if (c == 8)
			values[n++] = 49;
		else
			values[n++] = c + 40;
	} else if (gc->bg & COLOUR_FLAG_256) {
		values[n++] = 48;
		values[n++] = 5;
		values[n++] = gc->bg & 0xff;
	} else if (gc->bg & COLOUR_FLAG_RGB) {
		values[n++] = 48;
		values[n++] = 2;
		colour_split_rgb(gc->bg, &r, &g, &b);
		values[n++] = r;
		values[n++] = g;
		values[n++] = b;
	} else {
		switch (gc->bg) {
		case 0:
		case 1:
		case 2:
		case 3:
		case 4:
		case 5:
		case 6:
		case 7:
			values[n++] = gc->bg + 40;
			break;
		case 8:
			values[n++] = 49;
			break;
		case 90:
		case 91:
		case 92:
		case 93:
		case 94:
		case 95:
		case 96:
		case 97:
			values[n++] = gc->bg + 10;
			break;
		}
	}
	return (n);
}

/* Get underscore colour sequence. */
static size_t
grid_string_cells_us(const struct grid_cell *gc, int *values)
{
	size_t	n;
	u_char	r, g, b;
	int	c;

	n = 0;
	if (gc->us & COLOUR_FLAG_THEME) {
		c = colour_theme_terminal_colour(gc->us & 0xff);
		if (c == 8)
			values[n++] = 59;
		else {
			values[n++] = 58;
			values[n++] = 5;
			values[n++] = c;
		}
	} else if (gc->us & COLOUR_FLAG_256) {
		values[n++] = 58;
		values[n++] = 5;
		values[n++] = gc->us & 0xff;
	} else if (gc->us & COLOUR_FLAG_RGB) {
		values[n++] = 58;
		values[n++] = 2;
		colour_split_rgb(gc->us, &r, &g, &b);
		values[n++] = r;
		values[n++] = g;
		values[n++] = b;
	}
	return (n);
}

static inline char *
grid_append_str(char *p, char *end, const char *s, size_t slen)
{
	if (p + slen >= end)
		slen = (size_t)(end - p - 1);
	if (slen != 0) {
		memcpy(p, s, slen);
		p += slen;
	}
	return (p);
}

static inline char *
grid_append_int(char *p, char *end, int v)
{
	char	tmp[16];
	int	n = 0;
	u_int	u;

	if (v < 0) {
		if (p + 1 < end)
			*p++ = '-';
		u = 0u - (u_int)v;
	} else
		u = (u_int)v;

	do {
		tmp[n++] = '0' + (u % 10);
		u /= 10;
	} while (u != 0);

	while (n > 0 && p + 1 < end)
		*p++ = tmp[--n];
	return (p);
}

/* Add on SGR code. */
static char *
grid_string_cells_add_code(char *p, char *end, u_int n, int *s, int *newc,
    int *oldc, size_t nnewc, size_t noldc, int flags)
{
	u_int	i;
	int	reset = (n != 0 && s[0] == 0);

	if (nnewc == 0)
		return (p); /* no code to add */
	if (!reset &&
	    nnewc == noldc &&
	    memcmp(newc, oldc, nnewc * sizeof newc[0]) == 0)
		return (p); /* no reset and colour unchanged */
	if (reset && (newc[0] == 49 || newc[0] == 39))
		return (p); /* reset and colour default */

	if (flags & GRID_STRING_ESCAPE_SEQUENCES)
		p = grid_append_str(p, end, "\\033[", 5);
	else
		p = grid_append_str(p, end, "\033[", 2);
	for (i = 0; i < nnewc; i++) {
		p = grid_append_int(p, end, newc[i]);
		if (i + 1 < nnewc && p + 1 < end)
			*p++ = ';';
	}
	if (p + 1 < end)
		*p++ = 'm';
	return (p);
}

static int
grid_string_cells_add_hyperlink(char **pp, char *end, const char *id,
    const char *uri, int flags)
{
	char	*p = *pp;
	size_t	 idlen = strlen(id), urilen = strlen(uri);

	if (urilen + idlen + 17 >= (size_t)(end - p))
		return (0);

	if (flags & GRID_STRING_ESCAPE_SEQUENCES)
		p = grid_append_str(p, end, "\\033]8;", 7);
	else
		p = grid_append_str(p, end, "\033]8;", 4);
	if (idlen != 0) {
		p = grid_append_str(p, end, "id=", 3);
		p = grid_append_str(p, end, id, idlen);
		if (p + 1 < end)
			*p++ = ';';
	} else if (p + 1 < end)
		*p++ = ';';
	p = grid_append_str(p, end, uri, urilen);
	if (flags & GRID_STRING_ESCAPE_SEQUENCES)
		p = grid_append_str(p, end, "\\033\\\\", 6);
	else
		p = grid_append_str(p, end, "\033\\", 2);
	*pp = p;
	return (1);
}

/*
 * Returns ANSI code to set particular attributes (colour, bold and so on)
 * given a current state. Returns the number of bytes written to buf.
 */
static size_t
grid_string_cells_code(const struct grid_cell *lastgc,
    const struct grid_cell *gc, char *buf, size_t len, int flags,
    struct screen *sc, int *has_link)
{
	int			 oldc[64], newc[64], s[128];
	size_t			 noldc, nnewc, n, i;
	u_int			 attr = gc->attr, lastattr = lastgc->attr;
	const char		*uri, *id;
	char			*p = buf, *end = buf + len;

	static const struct {
		u_int	mask;
		u_int	code;
	} attrs[] = {
		{ GRID_ATTR_BRIGHT, 1 },
		{ GRID_ATTR_DIM, 2 },
		{ GRID_ATTR_ITALICS, 3 },
		{ GRID_ATTR_UNDERSCORE, 4 },
		{ GRID_ATTR_BLINK, 5 },
		{ GRID_ATTR_REVERSE, 7 },
		{ GRID_ATTR_HIDDEN, 8 },
		{ GRID_ATTR_STRIKETHROUGH, 9 },
		{ GRID_ATTR_UNDERSCORE_2, 42 },
		{ GRID_ATTR_UNDERSCORE_3, 43 },
		{ GRID_ATTR_UNDERSCORE_4, 44 },
		{ GRID_ATTR_UNDERSCORE_5, 45 },
		{ GRID_ATTR_OVERLINE, 53 },
	};
	static const u_int sgr_mask = GRID_ATTR_BRIGHT|GRID_ATTR_DIM|
	    GRID_ATTR_ITALICS|GRID_ATTR_UNDERSCORE|GRID_ATTR_BLINK|
	    GRID_ATTR_REVERSE|GRID_ATTR_HIDDEN|GRID_ATTR_STRIKETHROUGH|
	    GRID_ATTR_UNDERSCORE_2|GRID_ATTR_UNDERSCORE_3|
	    GRID_ATTR_UNDERSCORE_4|GRID_ATTR_UNDERSCORE_5|GRID_ATTR_OVERLINE;

	/* Fast no-op check when style is completely unchanged. */
	if (attr == lastattr && gc->fg == lastgc->fg && gc->bg == lastgc->bg &&
	    gc->us == lastgc->us && gc->link == lastgc->link) {
		buf[0] = '\0';
		return (0);
	}

	n = 0;

	/* If any attribute is removed, begin with 0. */
	if (((~attr & lastattr) & sgr_mask) ||
	    (lastgc->us != 8 && gc->us == 8)) {
		s[n++] = 0;
		lastattr &= GRID_ATTR_CHARSET;
	}
	/* For each attribute that is newly set, add its code. */
	if ((attr & ~lastattr) & sgr_mask) {
		for (i = 0; i < nitems(attrs); i++) {
			if ((attr & attrs[i].mask) &&
			    !(lastattr & attrs[i].mask))
				s[n++] = attrs[i].code;
		}
	}

	/* Write the attributes. */
	if (n > 0) {
		if (flags & GRID_STRING_ESCAPE_SEQUENCES)
			p = grid_append_str(p, end, "\\033[", 5);
		else
			p = grid_append_str(p, end, "\033[", 2);
		for (i = 0; i < n; i++) {
			if (s[i] < 10)
				p = grid_append_int(p, end, s[i]);
			else {
				p = grid_append_int(p, end, s[i] / 10);
				if (p + 1 < end)
					*p++ = ':';
				p = grid_append_int(p, end, s[i] % 10);
			}
			if (i + 1 < n && p + 1 < end)
				*p++ = ';';
		}
		if (p + 1 < end)
			*p++ = 'm';
	}

	/* If the foreground colour changed (or reset), write its parameters. */
	if ((n != 0 && s[0] == 0) || gc->fg != lastgc->fg) {
		nnewc = grid_string_cells_fg(gc, newc);
		noldc = grid_string_cells_fg(lastgc, oldc);
		p = grid_string_cells_add_code(p, end, n, s, newc, oldc, nnewc,
		    noldc, flags);
	}

	/* If the background colour changed (or reset), append its parameters. */
	if ((n != 0 && s[0] == 0) || gc->bg != lastgc->bg) {
		nnewc = grid_string_cells_bg(gc, newc);
		noldc = grid_string_cells_bg(lastgc, oldc);
		p = grid_string_cells_add_code(p, end, n, s, newc, oldc, nnewc,
		    noldc, flags);
	}

	/* If the underscore colour changed (or reset), append its parameters. */
	if ((n != 0 && s[0] == 0) || gc->us != lastgc->us) {
		nnewc = grid_string_cells_us(gc, newc);
		noldc = grid_string_cells_us(lastgc, oldc);
		p = grid_string_cells_add_code(p, end, n, s, newc, oldc, nnewc,
		    noldc, flags);
	}

	/* Append shift in/shift out if needed. */
	if ((attr & GRID_ATTR_CHARSET) && !(lastattr & GRID_ATTR_CHARSET)) {
		if (flags & GRID_STRING_ESCAPE_SEQUENCES)
			p = grid_append_str(p, end, "\\016", 4); /* SO */
		else if (p + 1 < end)
			*p++ = '\016';  /* SO */
	}
	if (!(attr & GRID_ATTR_CHARSET) && (lastattr & GRID_ATTR_CHARSET)) {
		if (flags & GRID_STRING_ESCAPE_SEQUENCES)
			p = grid_append_str(p, end, "\\017", 4); /* SI */
		else if (p + 1 < end)
			*p++ = '\017';  /* SI */
	}

	/* Add hyperlink if changed. */
	if (sc != NULL && sc->hyperlinks != NULL && lastgc->link != gc->link) {
		if (hyperlinks_get(sc->hyperlinks, gc->link, &uri, &id, NULL)) {
			*has_link = grid_string_cells_add_hyperlink(&p, end,
			    id, uri, flags);
		} else if (*has_link) {
			grid_string_cells_add_hyperlink(&p, end, "", "",
			    flags);
			*has_link = 0;
		}
	}

	*p = '\0';
	return ((size_t)(p - buf));
}

static inline void
grid_strbuf_ensure(char **buf, size_t *cap, size_t need)
{
	size_t	new_cap;

	if (need <= *cap)
		return;
	new_cap = (*cap == 0) ? 128 : *cap;
	while (new_cap < need)
		new_cap *= 2;
	*buf = xrealloc(*buf, new_cap);
	*cap = new_cap;
}

static inline void
grid_strbuf_emit_style(struct grid_cell **lastgc, const struct grid_cell *gc,
    int flags, struct screen *s, int *has_link, char **buf, size_t *off,
    size_t *cap)
{
	struct grid_cell	*lgc = *lastgc;
	char			 code[8192];
	size_t			 codelen;

	if (lgc->attr == gc->attr && lgc->fg == gc->fg && lgc->bg == gc->bg &&
	    lgc->us == gc->us && lgc->link == gc->link)
		return;
	codelen = grid_string_cells_code(lgc, gc, code, sizeof code, flags, s,
	    has_link);
	lgc->attr = gc->attr;
	lgc->fg = gc->fg;
	lgc->bg = gc->bg;
	lgc->us = gc->us;
	lgc->link = gc->link;
	if (codelen != 0) {
		grid_strbuf_ensure(buf, cap, *off + codelen + 1);
		memcpy(*buf + *off, code, codelen);
		*off += codelen;
	}
}

/* Convert cells into a string, appending to (*buf, *off, *cap). */
size_t
grid_string_cells_append(struct grid *gd, u_int px, u_int py, u_int nx,
    struct grid_cell **lastgc, int flags, struct screen *s, char **buf,
    size_t *off, size_t *cap)
{
	struct grid_cell	 gc;
	static struct grid_cell	 lastgc1;
	const char		*data;
	char			 code[8192];
	size_t			 size, codelen, start_off = *off;
	u_int			 xx, end, limit;
	int			 has_link = 0;
	int			 with_seq;
	const struct grid_line	*gl;

	if (lastgc != NULL && *lastgc == NULL) {
		memcpy(&lastgc1, &grid_default_cell, sizeof lastgc1);
		*lastgc = &lastgc1;
	}
	with_seq = (lastgc != NULL && (flags & GRID_STRING_WITH_SEQUENCES));

	gl = grid_peek_line(gd, py);
	if (gl == NULL)
		return (0);
	if (flags & GRID_STRING_EMPTY_CELLS)
		end = gl->cellsize;
	else
		end = gl->cellused;
	limit = px + nx;
	if (end > limit)
		end = limit;

	/* Fast paths for packed lines when not backslash-escaping. */
	if ((gl->flags & GRID_LINE_PACKED) &&
	    !(flags & GRID_STRING_ESCAPE_SEQUENCES) && px < end) {
		const u_char	*p = (const u_char *)gl->celldata;
		u_char		 tag = p[0];
		u_short		 store_n;

		if (tag == GRID_PACK_PLAIN_ASCII) {
			memcpy(&store_n, p + 1, sizeof store_n);
			if (with_seq) {
				grid_strbuf_emit_style(lastgc,
				    &grid_default_cell, flags, s, &has_link,
				    buf, off, cap);
			}
			u_int copy_end = (end < store_n) ? end : store_n;
			if (px < copy_end) {
				size_t n = copy_end - px;
				grid_strbuf_ensure(buf, cap, *off + n + 1);
				memcpy(*buf + *off, p + 3 + px, n);
				*off += n;
			}
			if (end > copy_end && !(flags & GRID_STRING_TRIM_SPACES)) {
				u_int sp_start = (px > copy_end) ? px : copy_end;
				size_t n = end - sp_start;
				grid_strbuf_ensure(buf, cap, *off + n + 1);
				memset(*buf + *off, ' ', n);
				*off += n;
			}
			goto done_cells;
		}

		if (tag == GRID_PACK_STYLED_ASCII) {
			int full_style = (p[1] & GRID_PACK_FLAG_FULL_STYLE) != 0;
			u_int nstyles = p[4];
			u_int st_sz = full_style ? GRID_STYLE_FULL_SIZE :
			    GRID_STYLE_COMPACT_SIZE;
			const u_char *styles = p + 5;
			const u_char *body = styles + nstyles * st_sz;
			u_short nruns;
			const u_char *runs, *chars;
			u_int col = 0, r;

			memcpy(&store_n, p + 2, sizeof store_n);
			memcpy(&nruns, body, sizeof nruns);
			runs = body + 2;
			chars = runs + nruns * 2;

			for (r = 0; r < nruns && col < end; r++) {
				u_int rlen = runs[r * 2 + 1];
				u_int rstart = col;
				u_int rend = col + rlen;
				col = rend;
				if (rend <= px)
					continue;
				if (rstart < px)
					rstart = px;
				if (rend > end)
					rend = end;
				if (with_seq) {
					struct grid_packed_style_full st;
					grid_load_packed_style(styles,
					    runs[r * 2], full_style, &st);
					grid_apply_packed_style(&gc, &st);
					grid_strbuf_emit_style(lastgc, &gc,
					    flags, s, &has_link, buf, off, cap);
				}
				size_t n = rend - rstart;
				grid_strbuf_ensure(buf, cap, *off + n + 1);
				memcpy(*buf + *off, chars + rstart, n);
				*off += n;
			}
			if (end > store_n) {
				u_int sp_start = (px > store_n) ? px : store_n;
				if (with_seq) {
					grid_strbuf_emit_style(lastgc,
					    &grid_cleared_cell, flags, s,
					    &has_link, buf, off, cap);
				}
				if (!(flags & GRID_STRING_TRIM_SPACES)) {
					size_t n = end - sp_start;
					grid_strbuf_ensure(buf, cap,
					    *off + n + 1);
					memset(*buf + *off, ' ', n);
					*off += n;
				}
			}
			goto done_cells;
		}

		if (tag == GRID_PACK_UTF8) {
			int full_style = (p[1] & GRID_PACK_FLAG_FULL_STYLE) != 0;
			u_int nstyles = p[4];
			u_int st_sz = full_style ? GRID_STYLE_FULL_SIZE :
			    GRID_STYLE_COMPACT_SIZE;
			const u_char *styles = p + 5;
			const u_char *sp = styles + nstyles * st_sz;
			struct grid_packed_style_full st;
			u_int col = 0;
			u_char cur_style = 0;

			memcpy(&store_n, p + 2, sizeof store_n);
			grid_load_packed_style(styles, 0, full_style, &st);
			grid_apply_packed_style(&gc, &st);

			while (col < end && col < store_n) {
				u_char op = *sp++;
				if (op == GRID_UTF8_OP_STYLE) {
					cur_style = *sp++;
					grid_load_packed_style(styles,
					    cur_style, full_style, &st);
					grid_apply_packed_style(&gc, &st);
					continue;
				}
				if (op >= 0x20 && op <= 0x7e) {
					if (col >= px &&
					    !(gc.flags & GRID_FLAG_PADDING)) {
						if (with_seq) {
							grid_strbuf_emit_style(
							    lastgc, &gc, flags,
							    s, &has_link, buf,
							    off, cap);
						}
						grid_strbuf_ensure(buf, cap,
						    *off + 2);
						(*buf)[(*off)++] = (char)op;
					}
					col++;
					continue;
				}
				if (op >= 0xe0 && op <= 0xef) {
					if (col >= px) {
						if (with_seq) {
							grid_strbuf_emit_style(
							    lastgc, &gc, flags,
							    s, &has_link, buf,
							    off, cap);
						}
						grid_strbuf_ensure(buf, cap,
						    *off + 4);
						(*buf)[(*off)++] = (char)op;
						(*buf)[(*off)++] = (char)sp[0];
						(*buf)[(*off)++] = (char)sp[1];
					}
					sp += 2;
					col += 2;
					continue;
				}
				if (op >= 0xc2 && op <= 0xdf) {
					if (col >= px) {
						if (with_seq) {
							grid_strbuf_emit_style(
							    lastgc, &gc, flags,
							    s, &has_link, buf,
							    off, cap);
						}
						grid_strbuf_ensure(buf, cap,
						    *off + 3);
						(*buf)[(*off)++] = (char)op;
						(*buf)[(*off)++] = (char)sp[0];
					}
					sp += 1;
					col++;
					continue;
				}
				if (op == GRID_UTF8_OP_3B_W1) {
					if (col >= px) {
						if (with_seq) {
							grid_strbuf_emit_style(
							    lastgc, &gc, flags,
							    s, &has_link, buf,
							    off, cap);
						}
						grid_strbuf_ensure(buf, cap,
						    *off + 4);
						(*buf)[(*off)++] = (char)sp[0];
						(*buf)[(*off)++] = (char)sp[1];
						(*buf)[(*off)++] = (char)sp[2];
					}
					sp += 3;
					col++;
					continue;
				}
				if (op == GRID_UTF8_OP_RAW) {
					utf8_char uc;
					memcpy(&uc, sp, sizeof uc);
					sp += sizeof uc;
					if (col >= px &&
					    !(gc.flags & GRID_FLAG_PADDING)) {
						if (with_seq) {
							grid_strbuf_emit_style(
							    lastgc, &gc, flags,
							    s, &has_link, buf,
							    off, cap);
						}
						if (gc.flags & GRID_FLAG_TAB) {
							grid_strbuf_ensure(buf,
							    cap, *off + 2);
							(*buf)[(*off)++] = '\t';
						} else {
							utf8_to_data(uc,
							    &gc.data);
							grid_strbuf_ensure(buf,
							    cap, *off +
							    gc.data.size + 1);
							memcpy(*buf + *off,
							    gc.data.data,
							    gc.data.size);
							*off += gc.data.size;
						}
					}
					col++;
					continue;
				}
				break;
			}
			if (end > store_n) {
				u_int sp_start = (px > store_n) ? px : store_n;
				if (with_seq) {
					grid_strbuf_emit_style(lastgc,
					    &grid_cleared_cell, flags, s,
					    &has_link, buf, off, cap);
				}
				if (!(flags & GRID_STRING_TRIM_SPACES)) {
					size_t n = end - sp_start;
					grid_strbuf_ensure(buf, cap,
					    *off + n + 1);
					memset(*buf + *off, ' ', n);
					*off += n;
				}
			}
			goto done_cells;
		}
	}

	for (xx = px; xx < end; xx++) {
		grid_get_cell1(gl, xx, &gc);
		if (gc.flags & GRID_FLAG_PADDING)
			continue;

		if (with_seq) {
			grid_strbuf_emit_style(lastgc, &gc, flags, s,
			    &has_link, buf, off, cap);
		}

		if (gc.flags & GRID_FLAG_TAB) {
			data = "\t";
			size = 1;
		} else {
			data = gc.data.data;
			size = gc.data.size;
			if ((flags & GRID_STRING_ESCAPE_SEQUENCES) &&
			    size == 1 &&
			    *data == '\\') {
				data = "\\\\";
				size = 2;
			}
		}

		grid_strbuf_ensure(buf, cap, *off + size + 1);
		memcpy(*buf + *off, data, size);
		*off += size;
	}

done_cells:
	if (has_link) {
		char *cp = code;
		grid_string_cells_add_hyperlink(&cp, code + sizeof code, "",
		    "", flags);
		codelen = (size_t)(cp - code);
		grid_strbuf_ensure(buf, cap, *off + codelen + 1);
		memcpy(*buf + *off, code, codelen);
		*off += codelen;
	}

	if (flags & GRID_STRING_TRIM_SPACES) {
		while (*off > start_off && (*buf)[*off - 1] == ' ')
			(*off)--;
	}
	grid_strbuf_ensure(buf, cap, *off + 1);
	(*buf)[*off] = '\0';

	return (*off - start_off);
}

/* Convert cells into a string. */
char *
grid_string_cells(struct grid *gd, u_int px, u_int py, u_int nx,
    struct grid_cell **lastgc, int flags, struct screen *s)
{
	char	*buf;
	size_t	 cap = 128, off = 0;

	buf = xmalloc(cap);
	buf[0] = '\0';
	grid_string_cells_append(gd, px, py, nx, lastgc, flags, s, &buf, &off,
	    &cap);
	return (buf);
}

/*
 * Duplicate a set of lines between two grids. Both source and destination
 * should be big enough.
 */
void
grid_duplicate_lines(struct grid *dst, u_int dy, struct grid *src, u_int sy,
    u_int ny)
{
	struct grid_line	*dstl, *srcl;
	u_int			 yy;

	if (dy + ny > dst->hsize + dst->sy)
		ny = dst->hsize + dst->sy - dy;
	if (sy + ny > src->hsize + src->sy)
		ny = src->hsize + src->sy - sy;
	grid_free_lines(dst, dy, ny);

	for (yy = 0; yy < ny; yy++) {
		srcl = &src->linedata[sy];
		dstl = &dst->linedata[dy];

		memcpy(dstl, srcl, sizeof *dstl);
		if (srcl->flags & GRID_LINE_PACKED) {
			struct grid_slab *slab =
			    (struct grid_slab *)srcl->extddata;
			if (slab != NULL)
				slab->refcnt++;
		} else {
			if (srcl->cellsize != 0) {
				dstl->celldata = xreallocarray(NULL,
				    srcl->cellsize, sizeof *dstl->celldata);
				memcpy(dstl->celldata, srcl->celldata,
				    srcl->cellsize * sizeof *dstl->celldata);
			} else
				dstl->celldata = NULL;
			if (srcl->extdsize != 0) {
				u_int cap = grid_extd_cap(srcl->extdsize);
				dstl->extdsize = srcl->extdsize;
				dstl->extddata = xreallocarray(NULL, cap,
				    sizeof *dstl->extddata);
				memcpy(dstl->extddata, srcl->extddata,
				    dstl->extdsize * sizeof *dstl->extddata);
			} else
				dstl->extddata = NULL;
		}

		sy++;
		dy++;
	}
}

/* Mark line as dead. */
static void
grid_reflow_dead(struct grid_line *gl)
{
	memset(gl, 0, sizeof *gl);
	gl->flags = GRID_LINE_DEAD;
}

/* Release cells discarded when a line is split or partially joined. */
static void
grid_reflow_trim(struct grid_line *gl, u_int used)
{
	if (gl->flags & GRID_LINE_PACKED)
		grid_unpack_line(gl);
	if (used == 0) {
		free(gl->celldata);
		gl->celldata = NULL;
	} else
		gl->celldata = xreallocarray(gl->celldata, used,
		    sizeof *gl->celldata);
	gl->cellsize = gl->cellused = used;
	grid_compact_line_unpacked(gl);
}

/* Add lines, return the first new one. */
static struct grid_line *
grid_reflow_add(struct grid *gd, u_int n)
{
	struct grid_line	*gl;
	u_int			 sy = gd->sy + n;

	grid_ensure_lines(gd, sy);
	gl = &gd->linedata[gd->sy];
	memset(gl, 0, n * (sizeof *gl));
	gd->sy = sy;
	return (gl);
}

/* Move a line across. */
static struct grid_line *
grid_reflow_move(struct grid *gd, struct grid_line *from)
{
	struct grid_line	*to;

	to = grid_reflow_add(gd, 1);
	memcpy(to, from, sizeof *to);
	grid_reflow_dead(from);
	return (to);
}

/* Join line below onto this one. */
static void
grid_reflow_join(struct grid *target, struct grid *gd, u_int sx, u_int yy,
    u_int width, int already)
{
	struct grid_line	*gl, *from = NULL;
	struct grid_cell	 gc;
	u_int			 lines, left, i, to, line, want = 0;
	u_int			 at;
	int			 wrapped = 1;

	/*
	 * Add a new target line.
	 */
	if (!already) {
		to = target->sy;
		gl = grid_reflow_move(target, &gd->linedata[yy]);
	} else {
		to = target->sy - 1;
		gl = &target->linedata[to];
	}
	at = gl->cellused;

	/*
	 * Loop until no more to consume or the target line is full.
	 */
	lines = 0;
	for (;;) {
		/*
		 * If this is now the last line, there is nothing more to be
		 * done.
		 */
		if (yy + 1 + lines == gd->hsize + gd->sy)
			break;
		line = yy + 1 + lines;

		/* If the next line is empty, skip it. */
		if (~gd->linedata[line].flags & GRID_LINE_WRAPPED)
			wrapped = 0;
		if (gd->linedata[line].cellused == 0) {
			if (!wrapped)
				break;
			lines++;
			continue;
		}

		/*
		 * Is the destination line now full? Copy the first character
		 * separately because we need to leave "from" set to the last
		 * line if this line is full.
		 */
		grid_get_cell1(&gd->linedata[line], 0, &gc);
		if (width + gc.data.width > sx)
			break;
		width += gc.data.width;
		grid_set_cell(target, at, to, &gc);
		at++;

		/* Join as much more as possible onto the current line. */
		from = &gd->linedata[line];
		for (want = 1; want < from->cellused; want++) {
			grid_get_cell1(from, want, &gc);
			if (width + gc.data.width > sx)
				break;
			width += gc.data.width;

			grid_set_cell(target, at, to, &gc);
			at++;
		}
		lines++;

		/*
		 * If this line wasn't wrapped or we didn't consume the entire
		 * line, don't try to join any further lines.
		 */
		if (!wrapped || want != from->cellused || width == sx)
			break;
	}
	if (lines == 0 || from == NULL)
		return;

	/*
	 * If we didn't consume the entire final line, then remove what we did
	 * consume. If we consumed the entire line and it wasn't wrapped,
	 * remove the wrap flag from this line.
	 */
	left = from->cellused - want;
	if (left != 0) {
		grid_move_cells(gd, 0, want, yy + lines, left, 8);
		grid_reflow_trim(from, left);
		lines--;
	} else if (!wrapped)
		gl->flags &= ~GRID_LINE_WRAPPED;

	/* Remove the lines that were completely consumed. */
	for (i = yy + 1; i < yy + 1 + lines; i++) {
		grid_free_line(gd, i);
		grid_reflow_dead(&gd->linedata[i]);
	}

	/* Adjust scroll position. */
	if (gd->hscrolled > to + lines)
		gd->hscrolled -= lines;
	else if (gd->hscrolled > to)
		gd->hscrolled = to;
}

/* Split this line into several new ones */
static void
grid_reflow_split(struct grid *target, struct grid *gd, u_int sx, u_int yy,
    u_int at)
{
	struct grid_line	*gl = &gd->linedata[yy], *first;
	struct grid_cell	 gc;
	u_int			 line, lines, width, i, xx;
	u_int			 used = gl->cellused;
	int			 flags = gl->flags;

	/* How many lines do we need to insert? We know we need at least two. */
	if (~gl->flags & GRID_LINE_EXTENDED)
		lines = 1 + (gl->cellused - 1) / sx;
	else {
		lines = 2;
		width = 0;
		for (i = at; i < used; i++) {
			grid_get_cell1(gl, i, &gc);
			if (width + gc.data.width > sx) {
				lines++;
				width = 0;
			}
			width += gc.data.width;
		}
	}

	/* Insert new lines. */
	line = target->sy + 1;
	first = grid_reflow_add(target, lines);

	/* Copy sections from the original line. */
	width = 0;
	xx = 0;
	for (i = at; i < used; i++) {
		grid_get_cell1(gl, i, &gc);
		if (width + gc.data.width > sx) {
			target->linedata[line].flags |= GRID_LINE_WRAPPED;

			line++;
			width = 0;
			xx = 0;
		}
		width += gc.data.width;
		grid_set_cell(target, xx, line, &gc);
		xx++;
	}
	if (flags & GRID_LINE_WRAPPED)
		target->linedata[line].flags |= GRID_LINE_WRAPPED;

	/* Move the remainder of the original line. */
	grid_reflow_trim(gl, at);
	gl->flags |= GRID_LINE_WRAPPED;
	memcpy(first, gl, sizeof *first);
	grid_reflow_dead(gl);

	/* Adjust the scroll position. */
	if (yy <= gd->hscrolled)
		gd->hscrolled += lines - 1;

	/*
	 * If the original line had the wrapped flag and there is still space
	 * in the last new line, try to join with the next lines.
	 */
	if (width < sx && (flags & GRID_LINE_WRAPPED))
		grid_reflow_join(target, gd, sx, yy, width, 1);
}

/* Reflow lines on grid to new width. */
void
grid_reflow(struct grid *gd, u_int sx)
{
	struct grid		*target;
	struct grid_line	*gl;
	struct grid_cell	 gc;
	u_int			 yy, width, i, at;

	/*
	 * Create a destination grid. This is just used as a container for the
	 * line data and may not be fully valid.
	 */
	target = grid_create(gd->sx, 0, 0);

	/*
	 * Loop over each source line.
	 */
	for (yy = 0; yy < gd->hsize + gd->sy; yy++) {
		gl = &gd->linedata[yy];
		if (gl->flags & GRID_LINE_DEAD)
			continue;

		/*
		 * Work out the width of this line. at is the point at which
		 * the available width is hit, and width is the full line
		 * width.
		 */
		at = width = 0;
		if (~gl->flags & GRID_LINE_EXTENDED) {
			width = gl->cellused;
			if (width > sx)
				at = sx;
			else
				at = width;
		} else {
			for (i = 0; i < gl->cellused; i++) {
				grid_get_cell1(gl, i, &gc);
				if (at == 0 && width + gc.data.width > sx)
					at = i;
				width += gc.data.width;
			}
		}

		/*
		 * If the line is exactly right, just move it across
		 * unchanged.
		 */
		if (width == sx) {
			grid_reflow_move(target, gl);
			continue;
		}

		/*
		 * If the line is too big, it needs to be split, whether or not
		 * it was previously wrapped.
		 */
		if (width > sx) {
			grid_reflow_split(target, gd, sx, yy, at);
			continue;
		}

		/*
		 * If the line was previously wrapped, join as much as possible
		 * of the next line.
		 */
		if (gl->flags & GRID_LINE_WRAPPED)
			grid_reflow_join(target, gd, sx, yy, width, 0);
		else
			grid_reflow_move(target, gl);
	}

	/*
	 * Replace the old grid with the new.
	 */
	if (target->sy < gd->sy)
		grid_reflow_add(target, gd->sy - target->sy);
	gd->hsize = target->sy - gd->sy;
	if (gd->hscrolled > gd->hsize)
		gd->hscrolled = gd->hsize;
	free(gd->linedata);
	gd->linedata = target->linedata;
	gd->lcap = target->lcap;
	grid_slab_unref(target->active_slab);
	free(target->spare_slab);
	free(target->spare_celldata);
	free(target->spare_extddata);
	free(target);
	gd->scroll_generation++;
}

/* Convert to position based on wrapped lines. */
void
grid_wrap_position(struct grid *gd, u_int px, u_int py, u_int *wx, u_int *wy)
{
	u_int	ax = 0, ay = 0, yy;

	for (yy = 0; yy < py; yy++) {
		if (gd->linedata[yy].flags & GRID_LINE_WRAPPED)
			ax += gd->linedata[yy].cellused;
		else {
			ax = 0;
			ay++;
		}
	}
	if (px >= gd->linedata[yy].cellused)
		ax = UINT_MAX;
	else
		ax += px;
	*wx = ax;
	*wy = ay;
}

/* Convert position based on wrapped lines back. */
void
grid_unwrap_position(struct grid *gd, u_int *px, u_int *py, u_int wx, u_int wy)
{
	u_int	yy, ay = 0, ey = gd->hsize + gd->sy - 1;

	for (yy = 0; yy < gd->hsize + gd->sy - 1; yy++) {
		if (ay == wy)
			break;
		if (~gd->linedata[yy].flags & GRID_LINE_WRAPPED)
			ay++;
	}

	/*
	 * yy is now 0 on the unwrapped line which contains wx. Walk forwards
	 * until we find the end or the line now containing wx.
	 */
	if (wx == UINT_MAX) {
		while (yy < ey && gd->linedata[yy].flags & GRID_LINE_WRAPPED)
			yy++;
		wx = gd->linedata[yy].cellused;
	} else {
		while (gd->linedata[yy].flags & GRID_LINE_WRAPPED) {
			if (wx < gd->linedata[yy].cellused)
				break;
			wx -= gd->linedata[yy].cellused;
			yy++;
		}
	}
	*px = wx;
	*py = yy;
}

/* Get length of line. */
u_int
grid_line_length(struct grid *gd, u_int py)
{
	struct grid_cell	gc;
	u_int			px;

	px = grid_get_line(gd, py)->cellsize;
	if (px > gd->sx)
		px = gd->sx;
	while (px > 0) {
		grid_get_cell(gd, px - 1, py, &gc);
		if ((gc.flags & GRID_FLAG_PADDING) ||
		    gc.data.size != 1 ||
		    *gc.data.data != ' ')
			break;
		px--;
	}
	return (px);
}

/* Get last position on line, not including padding. */
u_int
grid_line_limit(struct grid *gd, u_int py)
{
	struct grid_cell	gc;
	u_int			px;

	px = grid_line_length(gd, py);
	if (px == 0)
		return (0);
	px--;
	while (px > 0) {
		grid_get_cell(gd, px, py, &gc);
		if (~gc.flags & GRID_FLAG_PADDING)
			break;
		px--;
	}
	return (px);
}

/* Check if character is in set. */
int
grid_in_set(struct grid *gd, u_int px, u_int py, const char *set)
{
	struct grid_cell	gc, tmp_gc;
	u_int			pxx;
	int			has_tab, has_space;

	has_tab = (strchr(set, '\t') != NULL);
	has_space = (strchr(set, ' ') != NULL);

	grid_get_cell(gd, px, py, &gc);
	if (gc.flags & GRID_FLAG_PADDING) {
		if (!has_tab && !has_space)
			return (0);
		pxx = px;
		do
			grid_get_cell(gd, --pxx, py, &tmp_gc);
		while (pxx > 0 && tmp_gc.flags & GRID_FLAG_PADDING);
		if (((has_tab || has_space) &&
		    (tmp_gc.flags & GRID_FLAG_TAB)) ||
		    (has_space && utf8_has_whitespace(&tmp_gc.data)))
			return (tmp_gc.data.width - (px - pxx));
		return (0);
	}
	if ((has_tab || has_space) && (gc.flags & GRID_FLAG_TAB))
		return (gc.data.width);
	if (has_space && utf8_has_whitespace(&gc.data))
		return (gc.data.width == 0 ? 1 : gc.data.width);
	return (utf8_cstrhas(set, &gc.data));
}

/* Line flags to string. */
const char *
grid_line_flags_string(int flags)
{
	static char	s[128];

	*s = '\0';
	if (flags & GRID_LINE_WRAPPED)
		strlcat(s, "WRAPPED,", sizeof s);
	if (flags & GRID_LINE_EXTENDED)
		strlcat(s, "EXTENDED,", sizeof s);
	if (flags & GRID_LINE_DEAD)
		strlcat(s, "DEAD,", sizeof s);
	if (flags & GRID_LINE_START_PROMPT)
		strlcat(s, "START_PROMPT,", sizeof s);
	if (flags & GRID_LINE_SECOND_PROMPT)
		strlcat(s, "SECOND_PROMPT,", sizeof s);
	if (flags & GRID_LINE_START_COMMAND)
		strlcat(s, "START_COMMAND,", sizeof s);
	if (flags & GRID_LINE_START_OUTPUT)
		strlcat(s, "START_OUTPUT,", sizeof s);
	if (flags & GRID_LINE_END_OUTPUT)
		strlcat(s, "END_OUTPUT,", sizeof s);
	if (flags & GRID_LINE_HYPERLINK)
		strlcat(s, "HYPERLINK,", sizeof s);
	if (*s == '\0')
		return ("NONE");
	s[strlen(s) - 1] = '\0';
	return (s);
}

/* Cell flags to string. */
const char *
grid_cell_flags_string(int flags)
{
	static char	s[128];

	*s = '\0';
	if (flags & GRID_FLAG_FG256)
		strlcat(s, "FG256,", sizeof s);
	if (flags & GRID_FLAG_BG256)
		strlcat(s, "BG256,", sizeof s);
	if (flags & GRID_FLAG_PADDING)
		strlcat(s, "PADDING,", sizeof s);
	if (flags & GRID_FLAG_EXTENDED)
		strlcat(s, "EXTENDED,", sizeof s);
	if (flags & GRID_FLAG_SELECTED)
		strlcat(s, "SELECTED,", sizeof s);
	if (flags & GRID_FLAG_CLEARED)
		strlcat(s, "CLEARED,", sizeof s);
	if (flags & GRID_FLAG_TAB)
		strlcat(s, "TAB,", sizeof s);
	if (flags & GRID_FLAG_NOPALETTE)
		strlcat(s, "NOPALETTE,", sizeof s);
	if (*s == '\0')
		return ("NONE");
	s[strlen(s) - 1] = '\0';
	return (s);
}

/* Cell attributes to string. */
const char *
grid_cell_attr_string(int attr)
{
	static char	s[256];

	*s = '\0';
	if (attr & GRID_ATTR_CHARSET)
		strlcat(s, "CHARSET,", sizeof s);
	if (attr & GRID_ATTR_BRIGHT)
		strlcat(s, "BRIGHT,", sizeof s);
	if (attr & GRID_ATTR_DIM)
		strlcat(s, "DIM,", sizeof s);
	if (attr & GRID_ATTR_UNDERSCORE)
		strlcat(s, "UNDERSCORE,", sizeof s);
	if (attr & GRID_ATTR_BLINK)
		strlcat(s, "BLINK,", sizeof s);
	if (attr & GRID_ATTR_REVERSE)
		strlcat(s, "REVERSE,", sizeof s);
	if (attr & GRID_ATTR_HIDDEN)
		strlcat(s, "HIDDEN,", sizeof s);
	if (attr & GRID_ATTR_ITALICS)
		strlcat(s, "ITALICS,", sizeof s);
	if (attr & GRID_ATTR_STRIKETHROUGH)
		strlcat(s, "STRIKETHROUGH,", sizeof s);
	if (attr & GRID_ATTR_UNDERSCORE_2)
		strlcat(s, "UNDERSCORE_2,", sizeof s);
	if (attr & GRID_ATTR_UNDERSCORE_3)
		strlcat(s, "UNDERSCORE_3,", sizeof s);
	if (attr & GRID_ATTR_UNDERSCORE_4)
		strlcat(s, "UNDERSCORE_4,", sizeof s);
	if (attr & GRID_ATTR_UNDERSCORE_5)
		strlcat(s, "UNDERSCORE_5,", sizeof s);
	if (attr & GRID_ATTR_OVERLINE)
		strlcat(s, "OVERLINE,", sizeof s);
	if (*s == '\0')
		return ("NONE");
	s[strlen(s) - 1] = '\0';
	return (s);
}
