#version 300 es
precision highp float;
out vec4 pixel;
uniform vec2 resolution;
uniform vec4 paths[9], bends[9];
uniform vec4 energy;    // speech activity, lows, mids, highs
uniform vec4 clocking;  // elapsed, smoothed light envelope, mode age, mode
uniform float scale;
uniform float breadth;
uniform float workAge;

float sat(float x) { return clamp(x,0.,1.); }
float sq(float x) { return x*x; }
float ink(float d) { return 1.-smoothstep(-.64/scale,.64/scale,d); }
float segment(vec2 p,vec2 a,vec2 b) {
    vec2 v=b-a;
    return length(p-a-v*sat(dot(p-a,v)/max(dot(v,v),.00001)));
}
float pill(vec2 p,float w,float h) {
    p.x-=clamp(p.x,-w+h,w-h);
    return length(p)-h;
}
float hash(vec2 p) {
    vec3 v=fract(p.xyx*vec3(.1031,.1030,.0973));
    v+=dot(v,v.yzx+33.33);
    return fract((v.x+v.y)*v.z);
}

const vec3 ice=vec3(.43,.89,1.);
const vec3 pearl=vec3(.97,.965,.98);
const vec3 lilac=vec3(.68,.53,1.);

float hairline(float y,float curve,float width) {
    float h=width*.5;
    float d=(y-curve)*inversesqrt(1.+sq(dFdx(curve)*scale));
    float aa=.77/scale;
    return smoothstep(-aa,aa,d+h)-smoothstep(-aa,aa,d-h);
}

// Both slope and curvature stay continuous as the peaks rise and fall.
vec4 contour(float u) {
    float x=clamp(u*8.,0.,7.99999);
    int i=int(x);
    float t=fract(x);
    vec4 bend=(2.-t)*bends[i]+(1.+t)*bends[i+1];
    return mix(paths[i],paths[i+1],t)-t*(1.-t)*bend;
}

vec3 waveform(vec3 base,vec2 p,float show,float grain) {
    float x=clamp(p.x/(72.*show),-1.,1.);
    // A smooth stretch around the centre, anchored at both tips. The
    // two halves trade a few pixels of width without a travelling phase.
    float x2=x*x;
    float bias=.22+.52*breadth;
    float u=.5+.5*(x*(.69+.31*x2)+(1.-x2)*(.025+bias*x2));
    float fade=1.-smoothstep(.62,1.,abs(x));
    float voice=smoothstep(.0,.45,max(energy.x,clocking.y));
    float rest=1.14*(1.-x*x)*sin(7.*x);
    // Compress the last bend into the centreline before fading the tips.
    float taper=1.-smoothstep(.50,.95,abs(x));
    vec4 y=show*(taper*contour(u)+rest*vec4(1.,-.64,.6,-.35));
    vec3 tint=mix(vec3(.27,.79,1.),vec3(.77,.57,1.),smoothstep(.13,.89,u));
    vec3 silk=mix(tint,pearl,.88);
    // Ease the pressure towards the tips. The most delicate strokes
    // recede on opposite sides, leaving one clear line through each bend.
    float pressure=1.-.42*x2;
    vec4 inked=vec4(hairline(p.y,y.x,.93*pressure),hairline(p.y,y.y,.69*pressure),
                    hairline(p.y,y.z,.50*pressure),hairline(p.y,y.w,.44*pressure));
    inked.zw*=vec2(.88-.33*x,.83+.41*x);
    inked*=mix(vec4(.68,.25,.0,.0),vec4(1.,.96,.69,.55),voice);
    // Recover subpixel coverage on a 1x output without widening the stroke.
    inked=mix(inked,sqrt(inked),vec4(.48,.59,.55,.48)/(scale*scale));
    inked*=fade*show*(1.+grain*.105);
    // A narrow band of dry pigment follows the space between the two
    // fastest traces. Anchor the grain to pixels, including during pauses.
    float span=abs(y.x-y.z);
    float paper=abs(p.y-.5*(y.x+y.z));
    float textureMask=smoothstep(1.,5.,span)*(1.-smoothstep(.0,.5*span+.45,paper));
    float flecks=smoothstep(.11,.69,grain);
    base=mix(base,tint,.34*voice*fade*textureMask*flecks);
    // The crossing of two strokes stays as fine as the foreground one.
    vec3 painted=base;
    painted=mix(painted,tint,inked.w);
    painted=mix(painted,mix(tint,pearl,.31),inked.z);
    painted=mix(painted,mix(tint,pearl,.29),inked.y);
    return mix(painted,silk,min(1.,inked.x));
}

// A narrow reflected edge, with enough black between it and the drawing.
vec3 edgeLight(vec2 p,float w,float h,float d,float level,float show) {
    float x=p.x/w;
    float skirt=1.-smoothstep(-.94,.06,p.y/h);
    vec3 hue=mix(vec3(.09,.59,1.),vec3(.42,.36,.96),smoothstep(-.84,.20,x));
    hue=mix(hue,vec3(.78,.37,.89),smoothstep(.05,.91,x));
    float tone=mix(energy.y,energy.z,smoothstep(-.8,.0,x));
    tone=mix(tone,energy.w,smoothstep(.0,.8,x));
    float drive=sat(.74*level+.26*tone);
    float wash=exp2(-sq(d/(3.+4.*drive)))*(.052+.125*drive);
    float lip=exp2(-sq(d/1.16))*(.12+.29*drive);
    return .85*show*skirt*hue*(wash+lip)*(.73+.44*smoothstep(.08,.83,abs(x)));
}

void main() {
    float elapsed=clocking.x,light=clocking.y,age=clocking.z,mode=clocking.w;
    float enter=1.-sq(sq(1.-sat(elapsed/.24)));
    float busy=smoothstep(0.,.19,workAge);
    float finish=mode==2. ? sat(min(age,workAge-.15)/.185) : 0.;
    float done=smoothstep(0.,1.,finish);
    float leave=mode==2. ? smoothstep(.33,.51,age) : mode==3. ? smoothstep(0.,.18,age) : 0.;
    float open=enter*(1.-leave);
    vec2 p=(gl_FragCoord.xy-.5*resolution)/scale;
    p.y+=8.*(1.-open);
    float w=mix(21.,mix(85.,mix(35.,21.,done),busy),open);
    float h=mix(11.,21.,open);
    float d=pill(p,w,h);
    float shadow=.21*exp2(-sq(max(0.,pill(p+vec2(0.,4.),w,h))/9.))
                +.11*exp2(-sq(max(0.,d)/1.85));
    float mask=ink(d);
    vec3 rgb=vec3(0.);
    if(d<1.) {
        float grain=hash(gl_FragCoord.xy)+hash(floor(p*1.35)+13.)-1.;
        vec3 base=max(vec3(0.),vec3(.009,.010,.015)+.021*grain);
        float rim=.103+.082*sat(.5+.5*p.y/h)+.046*sq(p.x/w);
        base+=vec3(.93,.96,1.)*rim*ink(-d-.74);
        float show=open*(1.-busy);
        base+=edgeLight(p,w,h,d,light,show)*(1.+grain*.075);
        if(show>.001 && abs(p.x)<74.*show)
            base=waveform(base,p,show,grain);
        float settle=smoothstep(.0,.64,finish);
        vec2 a=vec2(-6.5,.15), b=vec2(-2.,-4.25), c=vec2(7.,5.15);
        if (busy>0.) {
            for(int i=-1;i<=1;i++) {
                float k=float(i);
                float pulse=.5+.5*sin(workAge*10.-k*1.22);
                vec2 destination=vec2(9.*k,3.3*(pulse-.5));
                vec2 node=i<0?a:(i==0?b:c);
                vec2 center=mix(destination,node,settle);
                float radius=mix(1.55+.52*pulse,.83,settle);
                float opacity=mix(.72+.28*pulse,1.,settle)*smoothstep(.35,.93,busy);
                vec3 colour=i<0?ice:(i==0?lilac:pearl);
                float disc=length(p-center*open)-radius*open;
                colour=mix(colour,pearl,smoothstep(.34,.97,finish));
                base=mix(base,colour,opacity*ink(disc));
            }
        }
        if(finish>.38) {
            vec2 elbow=mix(a,b,smoothstep(.38,.65,finish));
            vec2 tip=mix(b,c,smoothstep(.62,1.,finish));
            float tick=segment(p,a,elbow);
            if(finish>.62) tick=min(tick,segment(p,b,tip));
            base=mix(base,pearl,smoothstep(.38,.62,finish)*ink(tick-.80));
        }
        rgb=min(base,vec3(1.))*mask;
    }
    pixel=vec4(rgb,mask+(1.-mask)*shadow)*smoothstep(0.,.6,open);
}
