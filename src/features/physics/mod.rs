//! Physics simulations & 3D dice: Vivy runs headless MuJoCo simulations and attaches the
//! rendered MP4 video to her Discord replies.
//!
//! - `mod.rs`: `simulate_physics` chat tool (custom self-contained MJCF XML → MP4)
//! - `dice.rs`: `/roll` slash command and `roll_physics_dice` chat tool (3D wooden dice tray)

pub mod dice;

use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::{info, warn};

use crate::ai::{ReplyFile, ToolDef, ToolReply};
use crate::core::interaction::ComponentInteraction;
use crate::core::{Asker, BotCtx, Command, Feature, Result, Stat, user_error};
use crate::util::media::ModelImage;
use crate::util::mujoco::{self, RenderRequest, Runner};

const TOOL: &str = "simulate_physics";
const DEFAULT_DURATION_SECS: f64 = 5.0;
const MIN_DURATION_SECS: f64 = 0.5;
const HARD_MAX_DURATION_SECS: f64 = 10.0;
const MIN_DIM: u32 = 64;
const MAX_DIM: u32 = 1280;

/// `[features.physics]` settings.
#[derive(Debug, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Python executable with `mujoco`, `numpy`, and `pillow` installed.
    /// Left out, uses `VIVY_MUJOCO_PYTHON` from the environment or `"python3"`.
    pub python: Option<String>,
    /// Maximum seconds a single simulation render may take before being killed.
    pub timeout_secs: u64,
    /// Maximum simulation duration Vivy can request, in seconds (capped at 10.0).
    pub max_duration_secs: f64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            python: None,
            timeout_secs: mujoco::DEFAULT_TIMEOUT_SECS,
            max_duration_secs: HARD_MAX_DURATION_SECS,
        }
    }
}

pub struct Physics;

#[async_trait]
impl Feature for Physics {
    fn name(&self) -> &'static str {
        "physics"
    }

    fn commands(&self) -> Vec<Command> {
        vec![dice::command()]
    }

    fn tools(&self) -> Vec<ToolDef> {
        vec![
            ToolDef {
                name: TOOL,
                description: "Run a 3D MuJoCo physics simulation from MJCF XML and attach the rendered MP4 video to your reply. \
Use this when someone asks for a physics simulation, demonstration, or 3D physics animation; not on your own. \
Write clean, self-contained MJCF XML (no external files: <include>, file=, meshdir, texturedir, assetdir, and content_type are forbidden). \
For a great-looking Filament PBR render: include <option integrator=\"implicitfast\"/>, a gradient skybox (<texture type=\"skybox\" builtin=\"gradient\" rgb1=\"0.22 0.28 0.38\" rgb2=\"0.05 0.07 0.10\" width=\"256\" height=\"256\"/>), \
two-point studio lighting (a warm key <light> casting shadows + a softer cool fill <light>), \
a ground <geom type=\"plane\" size=\"5 5 0.1\"/> with a procedural checker <texture type=\"2d\" builtin=\"checker\"/> + <material reflectance=\"0.12\" roughness=\"0.4\"/>, \
PBR <material>s with metallic/roughness/specular/shininess on vibrant moving bodies (box, sphere, capsule, cylinder, ellipsoid) with <freejoint/> or hinge/slide joints, \
and good camera framing (omit <camera> for automatic 3/4 framing on the scene, or add a named <camera> with pos and xyaxes/targetbody). \
The video goes out attached to your reply, so keep your accompanying text brief.",
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "mjcf": {
                            "type": "string",
                            "description": "Self-contained MuJoCo MJCF XML (<mujoco>...</mujoco>) describing the scene."
                        },
                        "duration": {
                            "type": "number",
                            "description": "Simulation length in seconds (0.5 to 10.0; default 5.0)."
                        },
                        "width": {
                            "type": "integer",
                            "description": "Optional video width in pixels (64 to 1280; leave omitted for automatic 960x720 on GPU / 640x480 on CPU)."
                        },
                        "height": {
                            "type": "integer",
                            "description": "Optional video height in pixels (64 to 1280; leave omitted for automatic 960x720 on GPU / 640x480 on CPU)."
                        },
                        "camera": {
                            "type": "string",
                            "description": "Optional camera: a named <camera> in the MJCF, \"orbit\" for a smooth 360° turntable, or \"track:<body_name>\" to follow a moving body. Leave out for automatic framing."
                        },
                        "initial_velocities": {
                            "type": "array",
                            "description": "Optional starting velocities so objects can be thrown, rolled, or spun without ramps. Each item: {\"body\": \"ball\", \"linear\": [vx, vy, vz], \"angular\": [wx, wy, wz]} (for a <freejoint/> body) or {\"joint\": \"hinge\", \"velocity\": 5.0}.",
                            "items": { "type": "object" }
                        },
                        "controls": {
                            "type": "array",
                            "description": "Optional timed or oscillating actuator controls for catapults, spinners, or walkers. Each item: {\"actuator\": \"name\", \"value\": 5.0, \"start\": 0.0, \"end\": 5.0, \"amp\": 0.0, \"freq\": 1.0, \"phase\": 0.0}.",
                            "items": { "type": "object" }
                        }
                    },
                    "required": ["mjcf"]
                }),
            },
            dice::tool_def(),
        ]
    }

    fn tool_status(&self, tool: &str, _args: &Value) -> Option<&'static str> {
        Some(match tool {
            TOOL => "🧪 Running physics simulation…",
            dice::TOOL_NAME => "🎲 Rolling 3D dice…",
            _ => return None,
        })
    }

    async fn stats(&self, _ctx: &BotCtx) -> Result<Vec<Stat>> {
        let health = mujoco::remote_health().await;
        Ok(vec![Stat::new("GPU Worker", health.display_stat())])
    }

    async fn on_component(
        &self,
        ctx: &BotCtx,
        interaction: &ComponentInteraction,
        action: &str,
    ) -> Result<()> {
        if let Some(expr) = action.strip_prefix("roll:") {
            return dice::handle_component(ctx, interaction, expr).await;
        }
        Ok(())
    }

    async fn run_tool_with_pictures(
        &self,
        ctx: &BotCtx,
        asker: &Asker,
        name: &str,
        args: &Value,
    ) -> Result<ToolReply> {
        let settings: Settings = ctx.config.feature("physics")?;
        let runner = Runner::from_config(settings.python.as_deref(), settings.timeout_secs);
        let max_video_bytes = ctx.upload_limit(asker.guild);
        if name == dice::TOOL_NAME {
            return dice::run_tool(&runner, args, max_video_bytes).await;
        }
        let mjcf = args
            .get("mjcf")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| user_error("provide self-contained MJCF XML in `mjcf`"))?;

        if let Err(err) = mujoco::validate_mjcf(mjcf) {
            return Err(user_error(err));
        }

        let max_duration = settings
            .max_duration_secs
            .clamp(MIN_DURATION_SECS, HARD_MAX_DURATION_SECS);
        let duration = args
            .get("duration")
            .and_then(Value::as_f64)
            .filter(|d| d.is_finite())
            .unwrap_or(DEFAULT_DURATION_SECS)
            .clamp(MIN_DURATION_SECS, max_duration);

        let width = args
            .get("width")
            .and_then(Value::as_u64)
            .map(|v| v.clamp(u64::from(MIN_DIM), u64::from(MAX_DIM)) as u32);
        let height = args
            .get("height")
            .and_then(Value::as_u64)
            .map(|v| v.clamp(u64::from(MIN_DIM), u64::from(MAX_DIM)) as u32);

        let camera = args
            .get("camera")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let empty_arr = json!([]);
        let initial_velocities = args
            .get("initial_velocities")
            .filter(|v| v.is_array())
            .unwrap_or(&empty_arr);
        let controls = args
            .get("controls")
            .filter(|v| v.is_array())
            .unwrap_or(&empty_arr);

        let req = RenderRequest {
            xml: mjcf,
            duration,
            width,
            height,
            camera,
            initial_velocities,
            controls,
            max_video_bytes,
        };
        let rendered = match mujoco::render_mjcf(&runner, &req).await {
            Ok(res) => res,
            Err(err) => {
                let msg = format!("{err:#}");
                warn!(channel = %asker.channel, "simulate_physics failed: {msg}");
                // Surface MuJoCo XML/runtime errors to Vivy so she can fix her MJCF and retry.
                return Err(user_error(format!(
                    "Physics simulation failed: {msg}. Check the MJCF XML and try again."
                )));
            }
        };

        let out_w = rendered.width;
        let out_h = rendered.height;
        info!(
            channel = %asker.channel,
            duration,
            width = out_w,
            height = out_h,
            bytes = rendered.mp4.len(),
            keyframes = rendered.keyframes.len(),
            "rendered physics simulation"
        );

        let images: Vec<ModelImage> = rendered
            .keyframes
            .into_iter()
            .map(|data| ModelImage {
                mime: "image/png",
                data,
            })
            .collect();

        Ok(ToolReply {
            text: format!(
                "The physics simulation ({duration:.1}s, {out_w}x{out_h}) is rendered and attached to your reply as simulation.mp4. The returned images show the mid-action and final frames so you can see what happened. Keep your message brief."
            ),
            images,
            files: vec![ReplyFile {
                name: "simulation.mp4".to_string(),
                data: rendered.mp4,
                note: format!("[Physics simulation video ({duration:.1}s)]"),
            }],
            opened: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_settings_are_sensible() {
        let settings = Settings::default();
        assert!(settings.python.is_none());
        assert_eq!(settings.timeout_secs, 60);
        assert!((settings.max_duration_secs - 10.0).abs() < f64::EPSILON);
    }

    #[test]
    fn tool_definitions_include_simulate_and_dice() {
        let tools = Physics.tools();
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].name, "simulate_physics");
        assert_eq!(tools[0].parameters["required"], json!(["mjcf"]));
        assert_eq!(tools[1].name, dice::TOOL_NAME);
        assert_eq!(tools[1].parameters["required"], json!(["expr"]));
    }
}
