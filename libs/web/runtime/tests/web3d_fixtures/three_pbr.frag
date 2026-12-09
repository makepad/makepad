#define PI 3.141592653589793
#define RECIPROCAL_PI 0.3183098861837907
#define EPSILON 1e-6
#define NUM_DIR_LIGHTS 1
#define NUM_POINT_LIGHTS 1
float pow2( const in float x ) { return x * x; }
float pow4( const in float x ) { float x2 = x * x; return x2 * x2; }
struct DirectionalLight { vec3 direction; vec3 color; };
struct PointLight { vec3 position; vec3 color; float distance; float decay; };
struct PhysicalMaterial { vec3 diffuseColor; float roughness; vec3 specularColor; float specularF90; };
uniform DirectionalLight directionalLights[ NUM_DIR_LIGHTS ];
uniform PointLight pointLights[ NUM_POINT_LIGHTS ];
uniform vec3 diffuse; uniform float roughness; uniform float metalness; uniform float envMapIntensity; uniform vec3 ambientLightColor;
uniform sampler2D normalMap; uniform vec2 normalScale; uniform samplerCube envMap;
uniform sampler2DShadow directionalShadowMap[ NUM_DIR_LIGHTS ]; uniform vec2 shadowMapSize; uniform float shadowBias;
varying vec3 vViewPosition; varying vec3 vNormal; varying vec2 vUv;
varying vec4 vDirectionalShadowCoord[ NUM_DIR_LIGHTS ];
vec3 F_Schlick( const in vec3 f0, const in float f90, const in float dotVH ) {
  float fresnel = exp2( ( - 5.55473 * dotVH - 6.98316 ) * dotVH );
  return f0 * ( 1.0 - fresnel ) + ( f90 * fresnel );
}
float V_GGX_SmithCorrelated( const in float alpha, const in float dotNL, const in float dotNV ) {
  float a2 = pow2( alpha );
  float gv = dotNL * sqrt( a2 + ( 1.0 - a2 ) * pow2( dotNV ) );
  float gl = dotNV * sqrt( a2 + ( 1.0 - a2 ) * pow2( dotNL ) );
  return 0.5 / max( gv + gl, EPSILON );
}
float D_GGX( const in float alpha, const in float dotNH ) {
  float a2 = pow2( alpha ); float denom = pow2( dotNH ) * ( a2 - 1.0 ) + 1.0;
  return RECIPROCAL_PI * a2 / pow2( denom );
}
vec3 BRDF_GGX( const in vec3 lightDir, const in vec3 viewDir, const in vec3 normal, const in PhysicalMaterial material ) {
  float alpha = pow2( material.roughness );
  vec3 halfDir = normalize( lightDir + viewDir );
  float dotNL = saturate( dot( normal, lightDir ) ); float dotNV = saturate( dot( normal, viewDir ) );
  float dotNH = saturate( dot( normal, halfDir ) ); float dotVH = saturate( dot( viewDir, halfDir ) );
  return F_Schlick( material.specularColor, material.specularF90, dotVH ) * ( V_GGX_SmithCorrelated( alpha, dotNL, dotNV ) * D_GGX( alpha, dotNH ) );
}
float getDistanceAttenuation( const in float lightDistance, const in float cutoffDistance, const in float decayExponent ) {
  float distanceFalloff = 1.0 / max( pow( lightDistance, decayExponent ), 0.01 );
  if ( cutoffDistance > 0.0 ) distanceFalloff *= pow2( saturate( 1.0 - pow4( lightDistance / cutoffDistance ) ) );
  return distanceFalloff;
}
vec3 perturbNormal2Arb( vec3 eye_pos, vec3 surf_norm, vec3 mapN, float faceDirection ) {
  vec3 q0 = dFdx( eye_pos.xyz ); vec3 q1 = dFdy( eye_pos.xyz );
  vec2 st0 = dFdx( vUv.st ); vec2 st1 = dFdy( vUv.st );
  vec3 N = surf_norm; vec3 q1perp = cross( q1, N ); vec3 q0perp = cross( N, q0 );
  vec3 T = q1perp * st0.x + q0perp * st1.x; vec3 B = q1perp * st0.y + q0perp * st1.y;
  float det = max( dot( T, T ), dot( B, B ) );
  float scale = ( det == 0.0 ) ? 0.0 : faceDirection * inversesqrt( det );
  return normalize( T * ( mapN.x * scale ) + B * ( mapN.y * scale ) + N * mapN.z );
}
void main() {
  float faceDirection = gl_FrontFacing ? 1.0 : - 1.0;
  vec3 normal = normalize( vNormal ) * faceDirection;
  vec3 mapN = texture2D( normalMap, vUv ).xyz * 2.0 - 1.0; mapN.xy *= normalScale;
  normal = perturbNormal2Arb( - vViewPosition, normal, mapN, faceDirection );
  vec3 viewDir = normalize( vViewPosition );
  PhysicalMaterial material;
  material.diffuseColor = diffuse * ( 1.0 - metalness );
  material.roughness = clamp( roughness, 0.0525, 1.0 );
  material.specularColor = mix( vec3( 0.04 ), diffuse, metalness );
  material.specularF90 = 1.0;
  vec3 direct = vec3( 0.0 );
  {
    DirectionalLight directionalLight = directionalLights[ 0 ];
    // Three.js's getShadow(), inlined: the compiler takes no sampler as a function argument yet.
    float shadow = 1.0;
    vec4 shadowCoord = vDirectionalShadowCoord[ 0 ];
    shadowCoord.xyz /= shadowCoord.w; shadowCoord.z += shadowBias;
    if ( shadowCoord.x >= 0.0 && shadowCoord.x <= 1.0 && shadowCoord.y >= 0.0 && shadowCoord.y <= 1.0 && shadowCoord.z <= 1.0 ) {
      vec2 texel = vec2( 1.0 ) / shadowMapSize; shadow = 0.0;
      for ( int x = - 1; x <= 1; x ++ ) for ( int y = - 1; y <= 1; y ++ )
        shadow += texture( directionalShadowMap[ 0 ], vec3( shadowCoord.xy + vec2( x, y ) * texel, shadowCoord.z ) );
      shadow /= 9.0;
    }
    vec3 irradiance = saturate( dot( normal, directionalLight.direction ) ) * directionalLight.color * shadow;
    direct += irradiance * ( BRDF_GGX( directionalLight.direction, viewDir, normal, material ) + material.diffuseColor * RECIPROCAL_PI );
  }
  for ( int i = 0; i < NUM_POINT_LIGHTS; i ++ ) {
    PointLight pointLight = pointLights[ i ];
    vec3 lVector = pointLight.position + vViewPosition;
    vec3 dir = normalize( lVector );
    vec3 color = pointLight.color * getDistanceAttenuation( length( lVector ), pointLight.distance, pointLight.decay );
    direct += saturate( dot( normal, dir ) ) * color * ( BRDF_GGX( dir, viewDir, normal, material ) + material.diffuseColor * RECIPROCAL_PI );
  }
  vec3 env = textureLod( envMap, reflect( - viewDir, normal ), material.roughness * 8.0 ).rgb * envMapIntensity;
  gl_FragColor = vec4( direct + ambientLightColor * material.diffuseColor + env * material.specularColor, 1.0 );
  gNormal = vec4( normal * 0.5 + 0.5, 1.0 );
}
