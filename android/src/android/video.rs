//! Camera frames as a GL texture (SurfaceTexture) and the quad that draws
//! them, transformed, to the screen and to the encoder's input surface.

use super::platform::Platform;
use crate::geom::Affine;
use anyhow::{Result, anyhow, bail};
use glow::HasContext;
use jni::objects::JValue;
use ndk_sys as sys;

const TEXTURE_EXTERNAL_OES: u32 = 0x8D65;

/// A `SurfaceTexture` bound to an external GL texture; the camera renders
/// into [`CameraTexture::window`].
pub struct CameraTexture {
    gl: std::sync::Arc<glow::Context>,
    tex: glow::Texture,
    st: *mut sys::ASurfaceTexture,
    window: *mut sys::ANativeWindow,
    jobj: Option<jni::objects::GlobalRef>,
    vm: *mut jni::sys::JavaVM,
    last_ts: i64,
    matrix: [f32; 16],
}

impl CameraTexture {
    /// `size` is the camera stream size (sensor landscape, as listed).
    /// Needs the GL context current, here and when dropped.
    pub fn new(gl: &std::sync::Arc<glow::Context>, platform: &Platform, size: (i32, i32)) -> Result<Self> {
        let tex = unsafe {
            let tex = gl.create_texture().map_err(|e| anyhow!("create texture: {e}"))?;
            gl.bind_texture(TEXTURE_EXTERNAL_OES, Some(tex));
            gl.tex_parameter_i32(TEXTURE_EXTERNAL_OES, glow::TEXTURE_MIN_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(TEXTURE_EXTERNAL_OES, glow::TEXTURE_MAG_FILTER, glow::LINEAR as i32);
            gl.tex_parameter_i32(TEXTURE_EXTERNAL_OES, glow::TEXTURE_WRAP_S, glow::CLAMP_TO_EDGE as i32);
            gl.tex_parameter_i32(TEXTURE_EXTERNAL_OES, glow::TEXTURE_WRAP_T, glow::CLAMP_TO_EDGE as i32);
            gl.bind_texture(TEXTURE_EXTERNAL_OES, None);
            tex
        };
        // From here on, Drop cleans up whatever was created.
        let mut me = Self {
            gl: gl.clone(),
            tex,
            st: std::ptr::null_mut(),
            window: std::ptr::null_mut(),
            jobj: None,
            vm: platform.vm_ptr(),
            last_ts: 0,
            matrix: [0.0; 16],
        };
        let (jobj, st) = platform
            .with(|env, _| {
                let obj = env.new_object("android/graphics/SurfaceTexture", "(I)V", &[JValue::Int(tex.0.get() as i32)])?;
                // The camera picks its stream size from this.
                env.call_method(&obj, "setDefaultBufferSize", "(II)V", &[JValue::Int(size.0), JValue::Int(size.1)])?;
                let st = unsafe { sys::ASurfaceTexture_fromSurfaceTexture(env.get_raw().cast(), obj.as_raw().cast()) };
                Ok((env.new_global_ref(&obj)?, st))
            })
            .map_err(|e| anyhow!("SurfaceTexture: {e}"))?;
        me.jobj = Some(jobj);
        if st.is_null() {
            bail!("ASurfaceTexture_fromSurfaceTexture failed");
        }
        me.st = st;
        me.window = unsafe { sys::ASurfaceTexture_acquireANativeWindow(st) };
        if me.window.is_null() {
            bail!("ASurfaceTexture_acquireANativeWindow failed");
        }
        Ok(me)
    }

    pub fn window(&self) -> *mut sys::ANativeWindow {
        self.window
    }

    pub fn texture(&self) -> glow::Texture {
        self.tex
    }

    /// Latches the next camera frame (needs the GL context current).
    /// Returns its timestamp in ns if it is a new one.
    pub fn update(&mut self) -> Option<i64> {
        unsafe {
            if sys::ASurfaceTexture_updateTexImage(self.st) != 0 {
                return None;
            }
            let ts = sys::ASurfaceTexture_getTimestamp(self.st);
            if ts == self.last_ts {
                return None;
            }
            self.last_ts = ts;
            sys::ASurfaceTexture_getTransformMatrix(self.st, self.matrix.as_mut_ptr());
            Some(ts)
        }
    }

    /// Whether a frame has arrived yet.
    pub fn has_frame(&self) -> bool {
        self.last_ts != 0
    }

    pub fn matrix(&self) -> &[f32; 16] {
        &self.matrix
    }
}

impl Drop for CameraTexture {
    /// The camera must have stopped writing into `window` (device closed).
    fn drop(&mut self) {
        unsafe {
            if !self.window.is_null() {
                sys::ANativeWindow_release(self.window);
            }
            if !self.st.is_null() {
                sys::ASurfaceTexture_release(self.st);
            }
        }
        if let Some(obj) = self.jobj.take()
            && let Ok(vm) = unsafe { jni::JavaVM::from_raw(self.vm) }
            && let Ok(mut env) = vm.attach_current_thread_permanently()
        {
            let _ = env.call_method(&obj, "release", "()V", &[]);
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
        }
        unsafe { self.gl.delete_texture(self.tex) };
    }
}

const VERTEX: &str = "#version 100
attribute vec2 aPos;
uniform vec3 uRow0;
uniform vec3 uRow1;
varying vec2 vTex;
void main() {
    vec3 p = vec3(aPos, 1.0);
    vTex = vec2(dot(uRow0, p), dot(uRow1, p));
    gl_Position = vec4(aPos * 2.0 - 1.0, 0.0, 1.0);
}
";

const FRAGMENT: &str = "#version 100
#extension GL_OES_EGL_image_external : require
#ifdef GL_FRAGMENT_PRECISION_HIGH
precision highp float;
#else
precision mediump float;
#endif
uniform samplerExternalOES uTex;
varying vec2 vTex;
void main() {
    gl_FragColor = texture2D(uTex, vTex);
}
";

/// Draws the camera texture as a full-viewport quad through an [`Affine`]
/// from output `(s, t)` to texture coordinates.
pub struct Blit {
    program: glow::Program,
    vbo: glow::Buffer,
    vao: Option<glow::VertexArray>,
    a_pos: u32,
    u_row0: Option<glow::UniformLocation>,
    u_row1: Option<glow::UniformLocation>,
    u_tex: Option<glow::UniformLocation>,
}

unsafe fn compile(gl: &glow::Context, kind: u32, src: &str) -> Result<glow::Shader> {
    unsafe {
        let s = gl.create_shader(kind).map_err(|e| anyhow!("create shader: {e}"))?;
        gl.shader_source(s, src);
        gl.compile_shader(s);
        if !gl.get_shader_compile_status(s) {
            let log = gl.get_shader_info_log(s);
            gl.delete_shader(s);
            bail!("shader: {log}");
        }
        Ok(s)
    }
}

impl Blit {
    pub fn new(gl: &glow::Context) -> Result<Self> {
        unsafe {
            let vs = compile(gl, glow::VERTEX_SHADER, VERTEX)?;
            let fs = compile(gl, glow::FRAGMENT_SHADER, FRAGMENT)?;
            let program = gl.create_program().map_err(|e| anyhow!("create program: {e}"))?;
            gl.attach_shader(program, vs);
            gl.attach_shader(program, fs);
            gl.link_program(program);
            gl.delete_shader(vs);
            gl.delete_shader(fs);
            if !gl.get_program_link_status(program) {
                bail!("link: {}", gl.get_program_info_log(program));
            }
            let a_pos = gl.get_attrib_location(program, "aPos").ok_or_else(|| anyhow!("no aPos"))?;
            let vbo = gl.create_buffer().map_err(|e| anyhow!("create buffer: {e}"))?;
            let quad: [f32; 8] = [0.0, 0.0, 1.0, 0.0, 0.0, 1.0, 1.0, 1.0];
            let bytes: Vec<u8> = quad.iter().flat_map(|f| f.to_ne_bytes()).collect();
            gl.bind_buffer(glow::ARRAY_BUFFER, Some(vbo));
            gl.buffer_data_u8_slice(glow::ARRAY_BUFFER, &bytes, glow::STATIC_DRAW);
            // Own VAO on ES3 so egui_glow's vertex state is never touched.
            let vao = if gl.version().major >= 3 { gl.create_vertex_array().ok() } else { None };
            if let Some(v) = vao {
                gl.bind_vertex_array(Some(v));
                gl.vertex_attrib_pointer_f32(a_pos, 2, glow::FLOAT, false, 8, 0);
                gl.enable_vertex_attrib_array(a_pos);
                gl.bind_vertex_array(None);
            }
            gl.bind_buffer(glow::ARRAY_BUFFER, None);
            Ok(Self {
                u_row0: gl.get_uniform_location(program, "uRow0"),
                u_row1: gl.get_uniform_location(program, "uRow1"),
                u_tex: gl.get_uniform_location(program, "uTex"),
                program,
                vbo,
                vao,
                a_pos,
            })
        }
    }

    /// Sets every bit of state it depends on (egui_glow leaves blending,
    /// scissor, program and bindings changed).
    pub fn draw(&self, gl: &glow::Context, tex: glow::Texture, xf: &Affine, viewport: (i32, i32, i32, i32)) {
        let [a, b, c, d, e, f] = xf.0;
        unsafe {
            gl.viewport(viewport.0, viewport.1, viewport.2, viewport.3);
            gl.disable(glow::BLEND);
            gl.disable(glow::SCISSOR_TEST);
            gl.disable(glow::DEPTH_TEST);
            gl.disable(glow::CULL_FACE);
            gl.color_mask(true, true, true, true);
            gl.use_program(Some(self.program));
            gl.uniform_3_f32(self.u_row0.as_ref(), a, b, c);
            gl.uniform_3_f32(self.u_row1.as_ref(), d, e, f);
            gl.uniform_1_i32(self.u_tex.as_ref(), 0);
            gl.active_texture(glow::TEXTURE0);
            gl.bind_texture(TEXTURE_EXTERNAL_OES, Some(tex));
            match self.vao {
                Some(v) => gl.bind_vertex_array(Some(v)),
                None => {
                    gl.bind_buffer(glow::ARRAY_BUFFER, Some(self.vbo));
                    gl.vertex_attrib_pointer_f32(self.a_pos, 2, glow::FLOAT, false, 8, 0);
                    gl.enable_vertex_attrib_array(self.a_pos);
                }
            }
            gl.draw_arrays(glow::TRIANGLE_STRIP, 0, 4);
            match self.vao {
                Some(_) => gl.bind_vertex_array(None),
                None => {
                    gl.disable_vertex_attrib_array(self.a_pos);
                    gl.bind_buffer(glow::ARRAY_BUFFER, None);
                }
            }
            gl.bind_texture(TEXTURE_EXTERNAL_OES, None);
            gl.use_program(None);
        }
    }

    pub fn destroy(&self, gl: &glow::Context) {
        unsafe {
            gl.delete_program(self.program);
            gl.delete_buffer(self.vbo);
            if let Some(v) = self.vao {
                gl.delete_vertex_array(v);
            }
        }
    }
}
