#define NUM_DIR_LIGHTS 1
uniform mat4 modelMatrix; uniform mat4 modelViewMatrix; uniform mat4 projectionMatrix; uniform mat3 normalMatrix;
uniform mat4 directionalShadowMatrix[ NUM_DIR_LIGHTS ];
attribute vec3 position; attribute vec3 normal; attribute vec2 uv;
varying vec3 vViewPosition; varying vec3 vNormal; varying vec2 vUv;
varying vec4 vDirectionalShadowCoord[ NUM_DIR_LIGHTS ];
void main() {
  vec4 worldPosition = modelMatrix * vec4( position, 1.0 );
  vec4 mvPosition = modelViewMatrix * vec4( position, 1.0 );
  vViewPosition = - mvPosition.xyz; vNormal = normalize( normalMatrix * normal ); vUv = uv;
  vDirectionalShadowCoord[ 0 ] = directionalShadowMatrix[ 0 ] * worldPosition;
  gl_Position = projectionMatrix * mvPosition;
}
