# zo.

[![CI](https://github.com/invisageable/zo/workflows/CI/badge.svg)](https://github.com/invisageable/zo/actions)
[![Discord](https://img.shields.io/badge/discord-compilords-7289DA?logo=discord)](https://discord.gg/JaNc4Nk5xw)
---

> *Turn your thoughts into type-safe software and Ui instantly.*

THE AiM OF THE PROJECT iS TO ENHANCE THE DEVELOPER EXPERiENCE, MAKiNG iT SEAMLESS TO BUiLD SOFTWARE THAT REFLECTS YOUR CREATiViTY. WE FOCUS ON DETAiLS THAT MATTER, WHERE TRANSFORMiNG YOUR THOUGHTS iNTO PROGRAMS iS NOT JUST EASY, BUT ENJOYABLE.

zo (pronounced `/zuː/` just like "zoo") iS A PRACTiCAL, LiGHTWEiGHT, CROSS-PLATFORM, GENERAL-PURPOSE PROGRAMMiNG LANGUAGE. TO SHiP, RUN AND BUiLD TYPE-SAFE DESKTOP, MOBiLE AND WEB APPLiCATiONS WiTH ONE CODE SOURCE. THE CORE LiBRARY iNCLUDES SEVERAL PACKAGES. PROViDERS ARE AVAiLABLE TO EXPAND THE LANGUAGE's CAPABiLiTiES.

**JOiN THE DEVOLUTiON.**

[home](https://zo.compilords.house) — [install](./crates/compiler/zo-notes/public/guidelines/01-install.md) — [initiation](https://zo.compilords.house/initiation) — [how-to](https://zo.compilords.house/how-to) — [spec](https://zo.compilords.house/spec) — [news](https://zo.compilords.house/news) — [benchmark](crates/compiler/zo-benches) — [discord](https://discord.gg/JaNc4Nk5xw)

## usage.

THiS PROGRAM DECLARES A COMPONENT (`counter`) COMPOSED BY TWO BUTTONS (`<button>`) AND A TEXT-BiNDiNG (`{count}`) ASSiGNED TO `0` BY DEFAULT. EACH BUTTON CONTAiNS AN EVENT (`@click`), ON CLiCK, iT TRiGGERS AND EXECUTES AN ACTiON TO DECREASE OR iNCREASE THE `count` VALUE. iT THEN RENDERS THE COMPONENT ViA A DiRECTiVE (`#render`).

  ```zo
  fun main() {
    mut count: int = 0;

    imu counter: </> ::= <>
      <button @click={fn() => count -= 1}>-</button>
      {count}
      <button @click={fn() => count += 1}>+</button>
    </>;

    #render counter;
  }
  ```

ONE LANGUAGE. ONE COMPiLER. ONE BiNARY. ONE WiNDOW. ALL PLATFORMS — SAME SOURCE.

---

<p align="center">
  <img width="324px" src="crates/compiler/zo-notes/public/assets/preview/preview-zo-zsx-desktop-counter.png">
  <img width="324px" src="crates/compiler/zo-notes/public/assets/preview/preview-zo-zsx-webview-counter.png">
  <img width="324px" src="crates/compiler/zo-notes/public/assets/preview/preview-zo-zsx-vision-home.png">
  <img width="324px" src="crates/compiler/zo-notes/public/assets/preview/preview-zo-zsx-vision-counter.png">
  <img width="324px" src="crates/compiler/zo-notes/public/assets/preview/preview-zo-zsx-watch-home.png">
  <img width="324px" src="crates/compiler/zo-notes/public/assets/preview/preview-zo-zsx-watch-counter.png">
  <img width="324px" src="crates/compiler/zo-notes/public/assets/preview/preview-zo-zsx-iphone-home.png">
  <img width="324px" src="crates/compiler/zo-notes/public/assets/preview/preview-zo-zsx-iphone-counter.png">
</p>

---

DEV MACHiNE:

```
Operating System  — Darwin 26.5.1 (ARM64)
Kernel Version    — 25.5.0
CPU               — Apple M3 Pro (12 cores)
Total Memory      — 18.0 GB
Available Memory  — 9.4 GB
```

> *zo is in early development and is not yet ready for production. Currently it supports desktop (ARM64), MacOS (iOS, tvOS, visionOS, watchOS), web (bundled or webview). We plan to support more — desktop (Linux, Windows) and mobile (Android). Styling is not yet fully unified across all platforms.*

> [!IMPORTANT]
> *This project is about having fun again. It is maintained by a small group of volunteers during their spare time. We're exploring. zo is not the new X or better than Y, zo is just different. Period. Be gentle.*

> [!CAUTION]
> *For transparency: regarding Ai usage, we're using Ai to build zo based on our architecture and [specification](https://zo.compilords.house/spec) (made by humans). The compiler currently covers over 1500 unit and integration tests.*

## showcase.

<p align="center">
  <a href="crates/compiler/zo-tests/programming/misato/primitives_showcase.zo">
    <img width="324px" src="crates/compiler/zo-notes/public/assets/preview/preview-zo-raylib-3d.gif">
  </a>
  <a href="crates/compiler/zo-tests/provider/raylib/arkanoid.zo">
    <img width="324px" src="crates/compiler/zo-notes/public/assets/preview/preview-zo-raylib-arkanoid.gif">
  </a>
  <a href="crates/compiler/zo-tests/provider/raylib/asteroids.zo">
    <img width="324px" src="crates/compiler/zo-notes/public/assets/preview/preview-zo-raylib-asteroids.gif">
  </a>
  <a href="crates/compiler/zo-tests/provider/raylib/life.zo">
    <img width="324px" src="crates/compiler/zo-notes/public/assets/preview/preview-zo-raylib-conway.gif">
  </a>
  <a href="crates/compiler/zo-tests/provider/raylib/mandelbrot_pool.zo">
    <img width="324px" src="crates/compiler/zo-notes/public/assets/preview/preview-zo-raylib-mandelbrot.gif">
  </a>
  <a href="crates/compiler/zo-tests/provider/raylib/follow_mouse.zo">
    <img width="324px" src="crates/compiler/zo-notes/public/assets/preview/preview-zo-raylib-mouse.gif">
  </a>
</p>

## sponsors & supports.

STARS, DONATiONS AND SPONSORS ARE WELCOME. SPREAD THE WORD e-ve-ry-where.

iF THiS PROJECT RESONATES WiTH YOU — PLEASE STAR iT. iT HELPS US GROW, ATTRACTS CONTRiBUTORS, AND VALiDATES THE DiRECTiON.

## credits.

THANKS TO:

<!-- alphabetic order -->

[@akimd](https://github.com/akimd)
[@geohot](https://github.com/geohot)
[@graydon](https://github.com/graydon)
[@j_blow](https://www.twitch.tv/j_blow)
[@ledruidd](https://github.com/ledruidd) 
[@mike_acton](https://x.com/mike_acton)
[@rvirding](https://github.com/rvirding)
[@SiegfriedEhret](https://github.com/SiegfriedEhret) 
[@tsoding](https://x.com/tsoding)
[@worrydream](https://x.com/worrydream)

<!-- end alphabetic order -->

> *« Merci à vous pour le turfu. TRiLU ! » — i10e*

## license.

[apache](./LICENSE-APACHE) — [mit](./LICENSE-MIT)

COPYRiGHT© **29** JULY **2024** — *PRESENT, [@invisageable](https://twitter.com/invisageable) ([@compilords](https://twitter.com/compilords)).*
