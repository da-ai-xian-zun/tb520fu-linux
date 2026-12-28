/* SPDX-License-Identifier: MIT */
/*
 * Offline Mesa EGL Headless acceptance harness for the libcamera DebayerEGL
 * 2D LSC shader extension (C3).
 *
 * Compiles the *actual* modified libcamera GLSL sources (bayer_1x_packed.frag,
 * bayer_unpacked.frag, identity.vert, bayer_unpacked.vert) with the same
 * `#version 100` / `#extension` / `#define` prefix order that
 * `eGL::pushEnv()` + `compileFragmentShader()` feed them, on Mesa's software
 * GLES2 (llvmpipe / lavapipe via EGL_PLATFORM_SURFACELESS_MESA), and renders a
 * synthetic 10-bit packed Bayer RGGB frame whose flat-field target was vignetted
 * and corner green-cast with the inverse of B2's 17x13x4 gc13a0 LSC mesh.
 *
 * It renders twice: baseline (no LSC) and the extended APPLY_LSC_2D program,
 * then reports corner/centre luminance ratio and corner green index
 * (identical metric definitions to B2 evaluate_reference.py).
 */
#define _GNU_SOURCE
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <GLES2/gl2.h>
#include <GLES2/gl2ext.h>

#include <errno.h>
#include <math.h>
#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifndef SHADER_DIR
#define SHADER_DIR "./shaders"
#endif

#define FRAME_W 640
#define FRAME_H 480
#define FRAME_STRIDE (FRAME_W * 5 / 4) /* RAW10P: 800 bytes per row */
#define LSC_COLS 17
#define LSC_ROWS 13
#define TARGET_LINEAR 0.35

static void logmsg(const char *fmt, ...)
{
	va_list ap;
	va_start(ap, fmt);
	vfprintf(stderr, fmt, ap);
	va_end(ap);
}

static char *read_file(const char *path, size_t *len_out)
{
	FILE *f = fopen(path, "rb");
	if (!f) {
		logmsg("read_file: %s: %s\n", path, strerror(errno));
		return NULL;
	}
	fseek(f, 0, SEEK_END);
	long n = ftell(f);
	fseek(f, 0, SEEK_SET);
	char *buf = calloc(1, (size_t)n + 1);
	if (!buf || fread(buf, 1, (size_t)n, f) != (size_t)n) {
		fclose(f);
		free(buf);
		return NULL;
	}
	fclose(f);
	buf[n] = '\0';
	if (len_out)
		*len_out = (size_t)n;
	return buf;
}

struct compile_result {
	char label[96];
	bool ok;
	char info[8192];
};

static struct compile_result g_results[64];
static int g_num_results;

/* Compile with the same pre-pended env lines as libcamera eGL::compileShader(). */
static GLuint compile_stage(GLenum type, const char *shader_dir, const char *file,
			    const char *const *env, int nenv, bool *ok, char *info,
			    size_t info_len)
{
	char path[1024];
	snprintf(path, sizeof(path), "%s/%s", shader_dir, file);
	size_t body_len = 0;
	char *body = read_file(path, &body_len);
	if (!body) {
		*ok = false;
		snprintf(info, info_len, "cannot read %s", path);
		return 0;
	}
	/* env lines are each newline-terminated by eGL::pushEnv() */
	size_t total = body_len + 1;
	for (int i = 0; i < nenv; i++)
		total += strlen(env[i]) + 1;
	char *src = calloc(1, total);
	if (!src) {
		free(body);
		*ok = false;
		return 0;
	}
	size_t off = 0;
	for (int i = 0; i < nenv; i++) {
		size_t l = strlen(env[i]);
		memcpy(src + off, env[i], l);
		off += l;
		src[off++] = '\n';
	}
	memcpy(src + off, body, body_len);
	free(body);

	GLuint sh = glCreateShader(type);
	const GLchar *srcs[1] = { src };
	GLint lens[1] = { (GLint)(off + body_len) };
	glShaderSource(sh, 1, srcs, lens);
	glCompileShader(sh);
	free(src);
	GLint status = GL_FALSE;
	glGetShaderiv(sh, GL_COMPILE_STATUS, &status);
	*ok = (status == GL_TRUE);
	if (!*ok) {
		GLint log_len = 0;
		glGetShaderiv(sh, GL_INFO_LOG_LENGTH, &log_len);
		if (log_len > 0) {
			char *tmp = calloc(1, (size_t)log_len + 1);
			glGetShaderInfoLog(sh, log_len, NULL, tmp);
			snprintf(info, info_len, "%s", tmp);
			free(tmp);
		} else {
			snprintf(info, info_len, "unknown compile error");
		}
		glDeleteShader(sh);
		return 0;
	}
	return sh;
}

static GLuint build_program(const char *shader_dir, const char *vertex_file,
			    const char *frag_file, const char *const *env, int nenv,
			    bool *ok, char *info, size_t info_len)
{
	GLuint vs = compile_stage(GL_VERTEX_SHADER, shader_dir, vertex_file, env, nenv, ok, info, info_len);
	if (!*ok)
		return 0;
	GLuint fs = compile_stage(GL_FRAGMENT_SHADER, shader_dir, frag_file, env, nenv, ok, info, info_len);
	if (!*ok) {
		glDeleteShader(vs);
		return 0;
	}
	GLuint prog = glCreateProgram();
	glAttachShader(prog, vs);
	glAttachShader(prog, fs);
	/* determine program link by drawing later; link now */
	glLinkProgram(prog);
	GLint linked = GL_FALSE;
	glGetProgramiv(prog, GL_LINK_STATUS, &linked);
	if (linked != GL_TRUE) {
		GLint log_len = 0;
		glGetProgramiv(prog, GL_INFO_LOG_LENGTH, &log_len);
		if (log_len > 0) {
			char *tmp = calloc(1, (size_t)log_len + 1);
			glGetProgramInfoLog(prog, log_len, NULL, tmp);
			snprintf(info, info_len, "%s", tmp);
			free(tmp);
		} else {
			snprintf(info, info_len, "program link failed");
		}
		*ok = false;
	}
	glDeleteShader(vs);
	glDeleteShader(fs);
	return *ok ? prog : 0;
}

static void record_result(const char *label, bool ok, const char *info)
{
	struct compile_result *r = &g_results[g_num_results++];
	snprintf(r->label, sizeof(r->label), "%s", label);
	r->ok = ok;
	snprintf(r->info, sizeof(r->info), "%s", info ? info : "");
}

/* ------------------------------------------------------------------------- */
/* B2 17x13x4 UQ<2,6> mesh sampling (replicates GL_LINEAR + CLAMP_TO_EDGE)    */
/* ------------------------------------------------------------------------- */

static const uint8_t *g_lsc; /* 17*13*4 bytes, R,Gr,Gb,B */

static double texel_bilinear(const uint8_t *table, int rows, int cols, double u,
			     double v, int ch)
{
	/* GL_LINEAR with CLAMP_TO_EDGE: texel centres at (i + 0.5) / cols. */
	double s = u * cols - 0.5;
	double t = v * rows - 0.5;
	if (s < 0.0)
		s = 0.0;
	if (s > cols - 1)
		s = cols - 1;
	if (t < 0.0)
		t = 0.0;
	if (t > rows - 1)
		t = rows - 1;
	int i0 = (int)floor(s);
	int j0 = (int)floor(t);
	double fx = s - i0;
	double fy = t - j0;
	int i1 = i0 + 1 < cols ? i0 + 1 : cols - 1;
	int j1 = j0 + 1 < rows ? j0 + 1 : rows - 1;
	double v00 = table[(j0 * cols + i0) * 4 + ch];
	double v10 = table[(j0 * cols + i1) * 4 + ch];
	double v01 = table[(j1 * cols + i0) * 4 + ch];
	double v11 = table[(j1 * cols + i1) * 4 + ch];
	double top = v00 + (v10 - v00) * fx;
	double bot = v01 + (v11 - v01) * fx;
	return (top + (bot - top) * fy) / 64.0; /* UQ<2,6>: 1.0 == 64 */
}

static int bayer_phase_channel(int x, int y)
{
	/* SRGGB10_CSI2P, firstRed = (0, 0):
	 * even row: R G R G ...  -> (even col)=R ch0, (odd col)=Gr ch1
	 * odd  row: G B G B ...  -> (even col)=Gb ch2, (odd col)=B ch3
	 */
	bool even_row = (y % 2) == 0;
	bool even_col = (x % 2) == 0;
	if (even_row)
		return even_col ? 0 : 1;
	return even_col ? 2 : 3;
}

/* ------------------------------------------------------------------------- */
/* Metrics (same patch definitions as B2 evaluate_reference.py)              */
/* ------------------------------------------------------------------------- */

struct metrics {
	double center_luma;
	double corner_luma[4];
	double corner_luma_mean;
	double corner_center_luma_ratio;
	double center_rgb[3];
	double corner_rgb[4][3];
	double center_green_index;
	double corner_green_index[4];
	double corner_green_index_mean;
	double corner_green_vs_center;
	double corner_rg_mean;
	double corner_bg_mean;
};

static void compute_metrics(const uint8_t *rgb, int w, int h, struct metrics *m)
{
	memset(m, 0, sizeof(*m));
	/* patches in floats as in B2 */
	struct {
		double y0, y1, x0, x1;
		int y0i, y1i, x0i, x1i;
	} patches[5];
	patches[0] = (typeof(patches[0])){ 0.40, 0.60, 0.40, 0.60 };
	patches[1] = (typeof(patches[0])){ 0.00, 0.12, 0.00, 0.12 };
	patches[2] = (typeof(patches[0])){ 0.00, 0.12, 0.88, 0.98 };
	patches[3] = (typeof(patches[0])){ 0.88, 0.98, 0.00, 0.12 };
	patches[4] = (typeof(patches[0])){ 0.88, 0.98, 0.88, 0.98 };
	for (int p = 0; p < 5; p++) {
		patches[p].y0i = (int)(patches[p].y0 * h);
		patches[p].y1i = (int)(patches[p].y1 * h);
		if (patches[p].y1i <= patches[p].y0i)
			patches[p].y1i = patches[p].y0i + 1;
		patches[p].x0i = (int)(patches[p].x0 * w);
		patches[p].x1i = (int)(patches[p].x1 * w);
		if (patches[p].x1i <= patches[p].x0i)
			patches[p].x1i = patches[p].x0i + 1;
	}

	double means[5][3];
	double luma[5];
	for (int p = 0; p < 5; p++) {
		double sum[3] = { 0, 0, 0 };
		double lsum = 0;
		long count = 0;
		for (int y = patches[p].y0i; y < patches[p].y1i; y++) {
			for (int x = patches[p].x0i; x < patches[p].x1i; x++) {
				const uint8_t *px = rgb + (y * w + x) * 3;
				double r = px[0] / 255.0, g = px[1] / 255.0, b = px[2] / 255.0;
				sum[0] += r;
				sum[1] += g;
				sum[2] += b;
				lsum += 0.2126 * r + 0.7152 * g + 0.0722 * b;
				count++;
			}
		}
		means[p][0] = sum[0] / count;
		means[p][1] = sum[1] / count;
		means[p][2] = sum[2] / count;
		luma[p] = lsum / count;
	}

	m->center_luma = luma[0];
	for (int ch = 0; ch < 3; ch++)
		m->center_rgb[ch] = means[0][ch];
	m->center_green_index = means[0][1] / fmax(1e-6, 0.5 * (means[0][0] + means[0][2]));
	for (int c = 0; c < 4; c++) {
		m->corner_luma[c] = luma[c + 1];
		for (int ch = 0; ch < 3; ch++)
			m->corner_rgb[c][ch] = means[c + 1][ch];
		m->corner_green_index[c] = means[c + 1][1] / fmax(1e-6, 0.5 * (means[c + 1][0] + means[c + 1][2]));
		m->corner_luma_mean += luma[c + 1] / 4.0;
		m->corner_green_index_mean += m->corner_green_index[c] / 4.0;
		m->corner_rg_mean += (means[c + 1][0] / means[c + 1][1]) / 4.0;
		m->corner_bg_mean += (means[c + 1][2] / means[c + 1][1]) / 4.0;
	}
	m->corner_center_luma_ratio = m->corner_luma_mean / fmax(1e-6, m->center_luma);
	m->corner_green_vs_center = m->corner_green_index_mean / fmax(1e-6, m->center_green_index);
}

/* ------------------------------------------------------------------------- */
/* Rendering                                                                 */
/* ------------------------------------------------------------------------- */

static bool render_frame(GLuint prog, GLuint tex_raw, GLuint tex_lsc, uint8_t *out_rgb,
			 bool use_lsc_uniforms)
{
	glUseProgram(prog);
	/* attributes: identity.vert has vertexIn(vec4), textureIn(vec2) */
	GLint loc_vertex = glGetAttribLocation(prog, "vertexIn");
	GLint loc_tex = glGetAttribLocation(prog, "textureIn");
	static const GLfloat vcoords[4][2] = { { -1.0f, -1.0f }, { -1.0f, 1.0f }, { 1.0f, 1.0f }, { 1.0f, -1.0f } };
	static const GLfloat tcoords[4][2] = { { 0.0f, 0.0f }, { 0.0f, 1.0f }, { 1.0f, 1.0f }, { 1.0f, 0.0f } };
	glEnableVertexAttribArray((GLuint)loc_vertex);
	glVertexAttribPointer((GLuint)loc_vertex, 2, GL_FLOAT, GL_TRUE, 2 * sizeof(GLfloat), vcoords);
	glEnableVertexAttribArray((GLuint)loc_tex);
	glVertexAttribPointer((GLuint)loc_tex, 2, GL_FLOAT, GL_TRUE, 2 * sizeof(GLfloat), tcoords);

	GLfloat img_size[2] = { FRAME_W, FRAME_H };
	GLfloat step[2] = { 1.0f / (float)(FRAME_STRIDE - 1), 1.0f / (float)(FRAME_H - 1) };
	GLfloat first_red[2] = { 0.0f, 0.0f };
	GLfloat stride_factor = 1.0f;
	GLfloat proj[16] = { 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1 };
	GLfloat awb[3] = { 1.0f, 1.0f, 1.0f };
	GLfloat blacklevel[3] = { 0.0f, 0.0f, 0.0f };
	GLfloat ccm[9] = { 1, 0, 0, 0, 1, 0, 0, 0, 1 }; /* column-major identity */

	glUniform2fv(glGetUniformLocation(prog, "tex_size"), 1, img_size);
	glUniform2fv(glGetUniformLocation(prog, "tex_step"), 1, step);
	glUniform2fv(glGetUniformLocation(prog, "tex_bayer_first_red"), 1, first_red);
	glUniform1f(glGetUniformLocation(prog, "stride_factor"), stride_factor);
	glUniformMatrix4fv(glGetUniformLocation(prog, "proj_matrix"), 1, GL_FALSE, proj);
	glUniform3fv(glGetUniformLocation(prog, "awb"), 1, awb);
	glUniform3fv(glGetUniformLocation(prog, "blacklevel"), 1, blacklevel);
	glUniformMatrix3fv(glGetUniformLocation(prog, "ccm"), 1, GL_FALSE, ccm);
	glUniform1f(glGetUniformLocation(prog, "gamma"), 1.0f);
	glUniform1f(glGetUniformLocation(prog, "contrastExp"), 1.0f);

	glActiveTexture(GL_TEXTURE0);
	glBindTexture(GL_TEXTURE_2D, tex_raw);
	glUniform1i(glGetUniformLocation(prog, "tex_y"), 0);
	if (use_lsc_uniforms) {
		glActiveTexture(GL_TEXTURE1);
		glBindTexture(GL_TEXTURE_2D, tex_lsc);
		GLint loc = glGetUniformLocation(prog, "lsc_tex");
		if (loc >= 0)
			glUniform1i(loc, 1);
	}

	GLenum err = glGetError();
	if (err != GL_NO_ERROR) {
		logmsg("GL error after uniform setup: 0x%x\n", err);
		return false;
	}
	glDrawArrays(GL_TRIANGLE_FAN, 0, 4);
	err = glGetError();
	if (err != GL_NO_ERROR) {
		logmsg("GL error after draw: 0x%x\n", err);
		return false;
	}
	glFinish();
	glPixelStorei(GL_PACK_ALIGNMENT, 1);
	glReadPixels(0, 0, FRAME_W, FRAME_H, GL_RGBA, GL_UNSIGNED_BYTE, out_rgb);
	err = glGetError();
	if (err != GL_NO_ERROR) {
		logmsg("GL error after readback: 0x%x\n", err);
		return false;
	}
	if (loc_vertex >= 0)
		glDisableVertexAttribArray((GLuint)loc_vertex);
	if (loc_tex >= 0)
		glDisableVertexAttribArray((GLuint)loc_tex);
	return true;
}

int main(int argc, char **argv)
{
	const char *shader_dir = SHADER_DIR;
	const char *lsc_bin = argc > 1 ? argv[1] : "/tmp/c3-lsc-test/lsc_gc13a0_5000_17x13x4_uq26.bin";
	const char *out_json = argc > 2 ? argv[2] : "/tmp/c3-lsc-out/lsc-egl-report.json";
	const char *out_prefix = argc > 3 ? argv[3] : "/tmp/c3-lsc-out/renders/lsc";
	const char *camera = argc > 4 ? argv[4] : "gc13a0";
	const char *ct = argc > 5 ? argv[5] : "5000";

	/* ---------------- mesh load ---------------- */
	size_t lsc_len = 0;
	char *lsc_raw = read_file(lsc_bin, &lsc_len);
	if (!lsc_raw) {
		logmsg("FATAL: cannot load LSC bin %s\n", lsc_bin);
		return 2;
	}
	if (lsc_len != LSC_COLS * LSC_ROWS * 4) {
		logmsg("FATAL: LSC bin size %zu != %d\n", lsc_len, LSC_COLS * LSC_ROWS * 4);
		return 2;
	}
	g_lsc = (const uint8_t *)lsc_raw;

	/* ---------------- EGL headless init ---------------- */
	PFNEGLGETPLATFORMDISPLAYEXTPROC get_platform_display =
		(PFNEGLGETPLATFORMDISPLAYEXTPROC)eglGetProcAddress("eglGetPlatformDisplayEXT");
	EGLDisplay dpy = EGL_NO_DISPLAY;
	if (get_platform_display)
		dpy = get_platform_display(EGL_PLATFORM_SURFACELESS_MESA, EGL_DEFAULT_DISPLAY, NULL);
	if (dpy == EGL_NO_DISPLAY)
		dpy = eglGetDisplay(EGL_DEFAULT_DISPLAY);
	if (dpy == EGL_NO_DISPLAY) {
		logmsg("FATAL: no EGL display\n");
		return 2;
	}
	EGLint major = 0, minor = 0;
	if (!eglInitialize(dpy, &major, &minor)) {
		logmsg("FATAL: eglInitialize failed 0x%x\n", eglGetError());
		return 2;
	}
	if (!eglBindAPI(EGL_OPENGL_ES_API)) {
		logmsg("FATAL: eglBindAPI(ES) failed\n");
		return 2;
	}
	const char *client_exts = eglQueryString(dpy, EGL_EXTENSIONS);
	EGLint cfg_attribs[] = {
		EGL_SURFACE_TYPE, EGL_PBUFFER_BIT,
		EGL_RENDERABLE_TYPE, EGL_OPENGL_ES2_BIT,
		EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8, EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
		EGL_NONE,
	};
	EGLConfig cfg;
	EGLint ncfg = 0;
	if (!eglChooseConfig(dpy, cfg_attribs, &cfg, 1, &ncfg) || ncfg < 1) {
		logmsg("FATAL: no EGL config (ES2 pbuffer RGBA8)\n");
		return 2;
	}
	EGLint pb_attribs[] = { EGL_WIDTH, 16, EGL_HEIGHT, 16, EGL_NONE };
	EGLSurface surf = eglCreatePbufferSurface(dpy, cfg, pb_attribs);
	EGLint ctx_attribs[] = { EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE };
	EGLContext ctx = eglCreateContext(dpy, cfg, EGL_NO_CONTEXT, ctx_attribs);
	if (ctx == EGL_NO_CONTEXT || !eglMakeCurrent(dpy, surf, surf, ctx)) {
		logmsg("FATAL: cannot make ES2 context current (0x%x)\n", eglGetError());
		return 2;
	}
	const char *gl_vendor = (const char *)glGetString(GL_VENDOR);
	const char *gl_renderer = (const char *)glGetString(GL_RENDERER);
	const char *gl_version = (const char *)glGetString(GL_VERSION);
	const char *gl_sl = (const char *)glGetString(GL_SHADING_LANGUAGE_VERSION);
	logmsg("EGL %d.%d | vendor=%s | renderer=%s | version=%s | glsl=%s\n",
	       major, minor, gl_vendor ? gl_vendor : "?",
	       gl_renderer ? gl_renderer : "?", gl_version ? gl_version : "?",
	       gl_sl ? gl_sl : "?");
	logmsg("EGL client extensions: %s\n", client_exts ? client_exts : "(none)");

	/* ---------------- shader compile matrix ---------------- */
	const char *env_base_version[] = { "#version 100", "#extension GL_OES_EGL_image_external : enable" };
	const char *env_raw10p[] = { "#version 100", "#extension GL_OES_EGL_image_external : enable", "#define RAW10P" };
	const char *env_raw12p[] = { "#version 100", "#extension GL_OES_EGL_image_external : enable", "#define RAW12P" };
	const char *env_raw10p_lsc[] = { "#version 100", "#extension GL_OES_EGL_image_external : enable", "#define RAW10P", "#define APPLY_LSC" };
	const char *env_raw10p_lsc2d[] = { "#version 100", "#extension GL_OES_EGL_image_external : enable", "#define RAW10P", "#define APPLY_LSC_2D" };
	const char *env_raw10p_lsc2d_swap[] = { "#version 100", "#extension GL_OES_EGL_image_external : enable", "#define RAW10P", "#define APPLY_LSC_2D", "#define SWAP_BLUE" };
	const char *env_raw12p_lsc[] = { "#version 100", "#extension GL_OES_EGL_image_external : enable", "#define RAW12P", "#define APPLY_LSC" };
	const char *env_raw12p_lsc2d[] = { "#version 100", "#extension GL_OES_EGL_image_external : enable", "#define RAW12P", "#define APPLY_LSC_2D" };
	const char *env_unpacked_lsc[] = { "#version 100", "#extension GL_OES_EGL_image_external : enable", "#define APPLY_LSC" };
	const char *env_unpacked_lsc2d[] = { "#version 100", "#extension GL_OES_EGL_image_external : enable", "#define APPLY_LSC_2D" };
	const char *env_unpacked10p_lsc2d[] = { "#version 100", "#extension GL_OES_EGL_image_external : enable", "#define RAW10P", "#define APPLY_LSC_2D" };
	const char *env_unpacked12p_lsc2d[] = { "#version 100", "#extension GL_OES_EGL_image_external : enable", "#define RAW12P", "#define APPLY_LSC_2D" };

	struct {
		const char *label;
		const char *vs;
		const char *fs;
		const char **env;
		int nenv;
	} cases[] = {
		{ "packed_raw10p", "identity.vert", "bayer_1x_packed.frag", env_raw10p, 3 },
		{ "packed_raw10p_lsc_legacy", "identity.vert", "bayer_1x_packed.frag", env_raw10p_lsc, 4 },
		{ "packed_raw10p_lsc_2d", "identity.vert", "bayer_1x_packed.frag", env_raw10p_lsc2d, 4 },
		{ "packed_raw10p_lsc_2d_swap_blue", "identity.vert", "bayer_1x_packed.frag", env_raw10p_lsc2d_swap, 5 },
		{ "packed_raw12p", "identity.vert", "bayer_1x_packed.frag", env_raw12p, 3 },
		{ "packed_raw12p_lsc_legacy", "identity.vert", "bayer_1x_packed.frag", env_raw12p_lsc, 4 },
		{ "packed_raw12p_lsc_2d", "identity.vert", "bayer_1x_packed.frag", env_raw12p_lsc2d, 4 },
		{ "unpacked_raw8", "bayer_unpacked.vert", "bayer_unpacked.frag", env_base_version, 2 },
		{ "unpacked_raw8_lsc_legacy", "bayer_unpacked.vert", "bayer_unpacked.frag", env_unpacked_lsc, 3 },
		{ "unpacked_raw8_lsc_2d", "bayer_unpacked.vert", "bayer_unpacked.frag", env_unpacked_lsc2d, 3 },
		{ "unpacked_raw10p_lsc_2d", "bayer_unpacked.vert", "bayer_unpacked.frag", env_unpacked10p_lsc2d, 4 },
		{ "unpacked_raw12p_lsc_2d", "bayer_unpacked.vert", "bayer_unpacked.frag", env_unpacked12p_lsc2d, 4 },
	};
	GLuint render_baseline_prog = 0, render_lsc2d_prog = 0;
	int ncases = (int)(sizeof(cases) / sizeof(cases[0]));
	for (int i = 0; i < ncases; i++) {
		bool ok = false;
		char info[8192] = "";
		GLuint prog = build_program(shader_dir, cases[i].vs, cases[i].fs, cases[i].env, cases[i].nenv, &ok, info, sizeof(info));
		record_result(cases[i].label, ok, info);
		if (!ok)
			logmsg("FAIL %s: %s\n", cases[i].label, info);
		else
			logmsg("ok   %s (vs=%s fs=%s)\n", cases[i].label, cases[i].vs, cases[i].fs);
		if (strcmp(cases[i].label, "packed_raw10p") == 0)
			render_baseline_prog = prog;
		else if (strcmp(cases[i].label, "packed_raw10p_lsc_2d") == 0)
			render_lsc2d_prog = prog;
		else if (prog)
			glDeleteProgram(prog);
	}

	/* ---------------- render target (FBO RGBA8) ---------------- */
	GLuint tex_out = 0, fbo = 0;
	glGenTextures(1, &tex_out);
	glBindTexture(GL_TEXTURE_2D, tex_out);
	glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA, FRAME_W, FRAME_H, 0, GL_RGBA, GL_UNSIGNED_BYTE, NULL);
	glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
	glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
	glGenFramebuffers(1, &fbo);
	glBindFramebuffer(GL_FRAMEBUFFER, fbo);
	glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, tex_out, 0);
	GLenum fbstatus = glCheckFramebufferStatus(GL_FRAMEBUFFER);
	if (fbstatus != GL_FRAMEBUFFER_COMPLETE) {
		logmsg("FATAL: FBO incomplete 0x%x\n", fbstatus);
		return 2;
	}
	glViewport(0, 0, FRAME_W, FRAME_H);
	glDisable(GL_DEPTH_TEST);
	glDisable(GL_BLEND);
	glClearColor(0, 0, 0, 0);
	glClear(GL_COLOR_BUFFER_BIT);

	/* ---------------- synthesize RAW10P Bayer frame ---------------- */
	const int raw_stride = FRAME_STRIDE;
	uint8_t *raw = calloc(1, (size_t)raw_stride * FRAME_H);
	int *px = calloc((size_t)FRAME_W * FRAME_H, sizeof(int));
	for (int y = 0; y < FRAME_H; y++) {
		for (int x = 0; x < FRAME_W; x++) {
			double u = (FRAME_W > 1) ? (double)x / (double)(FRAME_W - 1) : 0.0;
			double v = (FRAME_H > 1) ? (double)y / (double)(FRAME_H - 1) : 0.0;
			int ch = bayer_phase_channel(x, y);
			double gain = texel_bilinear(g_lsc, LSC_ROWS, LSC_COLS, u, v, ch);
			double raw_lin = TARGET_LINEAR / gain;
			if (raw_lin < 0.0)
				raw_lin = 0.0;
			if (raw_lin > 1.0)
				raw_lin = 1.0;
			int v10 = (int)llround(raw_lin * 1023.0);
			if (v10 < 0)
				v10 = 0;
			if (v10 > 1023)
				v10 = 1023;
			px[y * FRAME_W + x] = v10;
		}
	}
	/* Pack RAW10P: 4 pixels -> 5 bytes, MSB-aligned 10-bit lower byte then high bits */
	for (int y = 0; y < FRAME_H; y++) {
		uint8_t *row = raw + (size_t)y * raw_stride;
		for (int gx = 0; gx < FRAME_W; gx += 4) {
			int p0 = px[y * FRAME_W + gx + 0];
			int p1 = px[y * FRAME_W + gx + 1];
			int p2 = px[y * FRAME_W + gx + 2];
			int p3 = px[y * FRAME_W + gx + 3];
			/* MIPI CSI-2 RAW10: bytes 0..3 carry each pixel's 8 MSBs
			 * (p >> 2); byte 4 packs the 4 pixels' 2 LSBs. This is what
			 * bayer_1x_packed.frag reads (`center_bytes` MS byte).
			 */
			uint8_t *b = row + (gx / 4) * 5;
			b[0] = (uint8_t)((p0 >> 2) & 0xff);
			b[1] = (uint8_t)((p1 >> 2) & 0xff);
			b[2] = (uint8_t)((p2 >> 2) & 0xff);
			b[3] = (uint8_t)((p3 >> 2) & 0xff);
			b[4] = (uint8_t)((p0 & 0x3) |
					 ((p1 & 0x3) << 2) |
					 ((p2 & 0x3) << 4) |
					 ((p3 & 0x3) << 6));
		}
	}
	free(px);

	/* Input texture: GL_LUMINANCE, width = stride bytes, height = frame height */
	GLuint tex_raw = 0;
	glGenTextures(1, &tex_raw);
	glBindTexture(GL_TEXTURE_2D, tex_raw);
	glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
	glTexImage2D(GL_TEXTURE_2D, 0, GL_LUMINANCE, FRAME_STRIDE, FRAME_H, 0,
		     GL_LUMINANCE, GL_UNSIGNED_BYTE, raw);
	glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
	glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_NEAREST);
	glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
	glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);

	/* LSC texture: 17x13 RGBA8, GL_LINEAR + GL_CLAMP_TO_EDGE (same as debayer_egl.cpp) */
	GLuint tex_lsc = 0;
	glGenTextures(1, &tex_lsc);
	glBindTexture(GL_TEXTURE_2D, tex_lsc);
	glPixelStorei(GL_UNPACK_ALIGNMENT, 1);
	glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA, LSC_COLS, LSC_ROWS, 0, GL_RGBA, GL_UNSIGNED_BYTE, g_lsc);
	glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_LINEAR);
	glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MAG_FILTER, GL_LINEAR);
	glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_S, GL_CLAMP_TO_EDGE);
	glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_WRAP_T, GL_CLAMP_TO_EDGE);

	uint8_t *rgba_before = calloc((size_t)FRAME_W * FRAME_H * 4, 1);
	uint8_t *rgba_after = calloc((size_t)FRAME_W * FRAME_H * 4, 1);
	uint8_t *rgb_before = calloc((size_t)FRAME_W * FRAME_H * 3, 1);
	uint8_t *rgb_after = calloc((size_t)FRAME_W * FRAME_H * 3, 1);

	if (!render_baseline_prog || !render_lsc2d_prog) {
		logmsg("FATAL: render programs failed to build\n");
		return 2;
	}
	/* Bind output texture as FBO target; rendering squashes into RGBA8 */
	glBindFramebuffer(GL_FRAMEBUFFER, fbo);
	bool ok_before = render_frame(render_baseline_prog, tex_raw, tex_lsc, rgba_before, false);
	bool ok_after = render_frame(render_lsc2d_prog, tex_raw, tex_lsc, rgba_after, true);

	/* Convert readback (bottom-up RGBA) to top-down RGB for metrics + PNG dump */
	for (int y = 0; y < FRAME_H; y++) {
		int src_row = FRAME_H - 1 - y; /* top-down for metrics/PNG */
		for (int x = 0; x < FRAME_W; x++) {
			const uint8_t *ps = rgba_before + (src_row * FRAME_W + x) * 4;
			uint8_t *pd = rgb_before + (y * FRAME_W + x) * 3;
			pd[0] = ps[0];
			pd[1] = ps[1];
			pd[2] = ps[2];
			ps = rgba_after + (src_row * FRAME_W + x) * 4;
			pd = rgb_after + (y * FRAME_W + x) * 3;
			pd[0] = ps[0];
			pd[1] = ps[1];
			pd[2] = ps[2];
		}
	}

	/* ---------------- dump raw RGB + metrics ---------------- */
	char path[512];
	snprintf(path, sizeof(path), "%s_before.rgb", out_prefix);
	FILE *f = fopen(path, "wb");
	if (f) {
		fwrite(rgb_before, 1, (size_t)FRAME_W * FRAME_H * 3, f);
		fclose(f);
	}
	snprintf(path, sizeof(path), "%s_after.rgb", out_prefix);
	f = fopen(path, "wb");
	if (f) {
		fwrite(rgb_after, 1, (size_t)FRAME_W * FRAME_H * 3, f);
		fclose(f);
	}
	(void)ok_before;
	(void)ok_after;

	struct metrics mb, ma;
	compute_metrics(rgb_before, FRAME_W, FRAME_H, &mb);
	compute_metrics(rgb_after, FRAME_W, FRAME_H, &ma);

	double luma_err_before = fabs(mb.corner_center_luma_ratio - 1.0);
	double luma_err_after = fabs(ma.corner_center_luma_ratio - 1.0);
	double green_err_before = fabs(mb.corner_green_index_mean - 1.0);
	double green_err_after = fabs(ma.corner_green_index_mean - 1.0);
	double green_vs_center_err_before = fabs(mb.corner_green_vs_center - 1.0);
	double green_vs_center_err_after = fabs(ma.corner_green_vs_center - 1.0);
	double corner_green_max_err_after = 0.0;
	for (int c = 0; c < 4; c++) {
		double e = fabs(ma.corner_green_index[c] - 1.0);
		if (e > corner_green_max_err_after)
			corner_green_max_err_after = e;
	}

	bool compile_zero_errors = true;
	for (int i = 0; i < g_num_results; i++) {
		if (!g_results[i].ok)
			compile_zero_errors = false;
	}
	bool pass_luma = luma_err_after <= 0.02;               /* corner/centre luma within 2% */
	bool pass_green = green_err_after <= 0.005;            /* mean corner green index within 0.5% */
	bool pass_green_corners = corner_green_max_err_after <= 0.01;
	bool pass_green_vs_center = green_vs_center_err_after <= 0.005;
	/* Convergence: the residual error must be at most 25% of the pre-LSC error.
	 * A sensor whose corner green cast is already inside the 0.5% target before
	 * correction (gc13a2: 0.009%) only has to stay converged, not improve 4x.
	 */
	bool green_converged = (green_err_after <= green_err_before * 0.25) ||
			       (green_err_before <= 0.005 && green_err_after <= 0.005);
	bool pass_improved = green_converged &&
			     luma_err_after <= luma_err_before * 0.25;
	bool pass_all = compile_zero_errors && pass_luma && pass_green && pass_green_corners &&
			pass_green_vs_center && pass_improved && ok_before && ok_after;

	/* ---------------- write JSON report ---------------- */
	FILE *j = fopen(out_json, "w");
	if (!j) {
		logmsg("FATAL: cannot write %s\n", out_json);
		return 2;
	}
	fprintf(j, "{\n");
	fprintf(j, "  \"harness\": \"egl_lsc_test\",\n");
	fprintf(j, "  \"egl\": {\n");
	fprintf(j, "    \"version\": \"%d.%d\",\n", major, minor);
	fprintf(j, "    \"vendor\": \"%s\",\n", gl_vendor ? gl_vendor : "");
	fprintf(j, "    \"renderer\": \"%s\",\n", gl_renderer ? gl_renderer : "");
	fprintf(j, "    \"gl_version\": \"%s\",\n", gl_version ? gl_version : "");
	fprintf(j, "    \"glsl_version\": \"%s\"\n", gl_sl ? gl_sl : "");
	fprintf(j, "  },\n");
	fprintf(j, "  \"lsc\": {\"camera\": \"%s\", \"ct\": %s, \"cols\": %d, \"rows\": %d, \"channels\": [\"R\",\"Gr\",\"Gb\",\"B\"], \"format\": \"RGBA8 UQ<2,6> (1.0==64)\", \"bin\": \"%s\"},\n",
		camera, ct, LSC_COLS, LSC_ROWS, lsc_bin);
	fprintf(j, "  \"frame\": {\"width\": %d, \"height\": %d, \"raw_stride\": %d, \"bayer\": \"SRGGB10_CSI2P (firstRed=0,0)\", \"target_linear\": %.3f, \"preprocessing\": \"raw = target / bilinear(lsc_channel_at_phase); vignette + corner green cast synthesized from B2 mesh\"},\n",
		FRAME_W, FRAME_H, FRAME_STRIDE, TARGET_LINEAR);
	fprintf(j, "  \"shader_compile\": [\n");
	for (int i = 0; i < g_num_results; i++) {
		fprintf(j, "    {\"case\": \"%s\", \"ok\": %s, \"log\": \"", g_results[i].label, g_results[i].ok ? "true" : "false");
		for (const char *p = g_results[i].info; *p; p++) {
			if (*p == '"' || *p == '\\')
				fputc('\\', j);
			if (*p == '\n')
				fputs("\\n", j);
			else if ((unsigned char)*p >= 0x20)
				fputc(*p, j);
		}
		fprintf(j, "\"}%s\n", i + 1 < g_num_results ? "," : "");
	}
	fprintf(j, "  ],\n");
	fprintf(j, "  \"metrics_before_lsc\": {\n");
	fprintf(j, "    \"center_luma\": %.6f, \"corner_luma_mean\": %.6f, \"corner_center_luma_ratio\": %.6f,\n", mb.center_luma, mb.corner_luma_mean, mb.corner_center_luma_ratio);
	fprintf(j, "    \"center_rgb\": [%.6f, %.6f, %.6f],\n", mb.center_rgb[0], mb.center_rgb[1], mb.center_rgb[2]);
	fprintf(j, "    \"corner_rgb\": [[%.6f, %.6f, %.6f], [%.6f, %.6f, %.6f], [%.6f, %.6f, %.6f], [%.6f, %.6f, %.6f]],\n",
		mb.corner_rgb[0][0], mb.corner_rgb[0][1], mb.corner_rgb[0][2], mb.corner_rgb[1][0], mb.corner_rgb[1][1], mb.corner_rgb[1][2],
		mb.corner_rgb[2][0], mb.corner_rgb[2][1], mb.corner_rgb[2][2], mb.corner_rgb[3][0], mb.corner_rgb[3][1], mb.corner_rgb[3][2]);
	fprintf(j, "    \"center_green_index\": %.6f, \"corner_green_index\": [%.6f, %.6f, %.6f, %.6f], \"corner_green_index_mean\": %.6f, \"corner_green_vs_center\": %.6f,\n",
		mb.center_green_index, mb.corner_green_index[0], mb.corner_green_index[1], mb.corner_green_index[2], mb.corner_green_index[3], mb.corner_green_index_mean, mb.corner_green_vs_center);
	fprintf(j, "    \"corner_rg_mean\": %.6f, \"corner_bg_mean\": %.6f\n", mb.corner_rg_mean, mb.corner_bg_mean);
	fprintf(j, "  },\n");
	fprintf(j, "  \"metrics_after_lsc_2d\": {\n");
	fprintf(j, "    \"center_luma\": %.6f, \"corner_luma_mean\": %.6f, \"corner_center_luma_ratio\": %.6f,\n", ma.center_luma, ma.corner_luma_mean, ma.corner_center_luma_ratio);
	fprintf(j, "    \"center_rgb\": [%.6f, %.6f, %.6f],\n", ma.center_rgb[0], ma.center_rgb[1], ma.center_rgb[2]);
	fprintf(j, "    \"corner_rgb\": [[%.6f, %.6f, %.6f], [%.6f, %.6f, %.6f], [%.6f, %.6f, %.6f], [%.6f, %.6f, %.6f]],\n",
		ma.corner_rgb[0][0], ma.corner_rgb[0][1], ma.corner_rgb[0][2], ma.corner_rgb[1][0], ma.corner_rgb[1][1], ma.corner_rgb[1][2],
		ma.corner_rgb[2][0], ma.corner_rgb[2][1], ma.corner_rgb[2][2], ma.corner_rgb[3][0], ma.corner_rgb[3][1], ma.corner_rgb[3][2]);
	fprintf(j, "    \"center_green_index\": %.6f, \"corner_green_index\": [%.6f, %.6f, %.6f, %.6f], \"corner_green_index_mean\": %.6f, \"corner_green_vs_center\": %.6f,\n",
		ma.center_green_index, ma.corner_green_index[0], ma.corner_green_index[1], ma.corner_green_index[2], ma.corner_green_index[3], ma.corner_green_index_mean, ma.corner_green_vs_center);
	fprintf(j, "    \"corner_rg_mean\": %.6f, \"corner_bg_mean\": %.6f\n", ma.corner_rg_mean, ma.corner_bg_mean);
	fprintf(j, "  },\n");
	fprintf(j, "  \"checks\": {\n");
	fprintf(j, "    \"shader_compile_zero_errors\": %s,\n", compile_zero_errors ? "true" : "false");
	fprintf(j, "    \"vignette_error_before\": %.6f, \"vignette_error_after\": %.6f, \"luma_ratio_after_within_2pct\": %s,\n", luma_err_before, luma_err_after, pass_luma ? "true" : "false");
	fprintf(j, "    \"corner_green_error_before\": %.6f, \"corner_green_error_after\": %.6f, \"green_within_0p5pct\": %s,\n", green_err_before, green_err_after, pass_green ? "true" : "false");
	fprintf(j, "    \"corner_green_max_corner_error_after\": %.6f, \"all_corners_within_1pct\": %s,\n", corner_green_max_err_after, pass_green_corners ? "true" : "false");
	fprintf(j, "    \"corner_green_vs_center_error_before\": %.6f, \"corner_green_vs_center_error_after\": %.6f, \"green_vs_center_within_0p5pct\": %s,\n", green_vs_center_err_before, green_vs_center_err_after, pass_green_vs_center ? "true" : "false");
	fprintf(j, "    \"improvement_ratio_green\": %.3f, \"improvement_ratio_luma\": %.3f, \"converged\": %s,\n",
		green_err_before > 1e-9 ? green_err_after / green_err_before : 0.0,
		luma_err_before > 1e-9 ? luma_err_after / luma_err_before : 0.0,
		pass_improved ? "true" : "false");
	fprintf(j, "    \"pass_all\": %s\n", pass_all ? "true" : "false");
	fprintf(j, "  },\n");
	fprintf(j, "  \"outputs\": {\"before_rgb\": \"%s_before.rgb\", \"after_rgb\": \"%s_after.rgb\"}\n", out_prefix, out_prefix);
	fprintf(j, "}\n");
	fclose(j);

	logmsg("\n=== RESULT %s ===\n", pass_all ? "PASS" : "FAIL");
	logmsg("compile cases: %d/%d ok\n", ({ int n = 0; for (int i = 0; i < g_num_results; i++) if (g_results[i].ok) n++; n; }), g_num_results);
	logmsg("before: luma_ratio=%.6f corner_green_index=%.6f green_vs_center=%.6f\n",
	       mb.corner_center_luma_ratio, mb.corner_green_index_mean, mb.corner_green_vs_center);
	logmsg("after : luma_ratio=%.6f corner_green_index=%.6f green_vs_center=%.6f\n",
	       ma.corner_center_luma_ratio, ma.corner_green_index_mean, ma.corner_green_vs_center);
	logmsg("errors: luma %.6f -> %.6f | green %.6f -> %.6f | green_vs_center %.6f -> %.6f | max corner green %.6f\n",
	       luma_err_before, luma_err_after, green_err_before, green_err_after,
	       green_vs_center_err_before, green_vs_center_err_after, corner_green_max_err_after);
	logmsg("report: %s\n", out_json);
	logmsg("glsl_compile: %s\n", compile_zero_errors ? "zero errors" : "FAILED");

	free(rgb_before);
	free(rgb_after);
	free(rgba_before);
	free(rgba_after);
	free(raw);
	free(lsc_raw);
	return pass_all ? 0 : 1;
}
