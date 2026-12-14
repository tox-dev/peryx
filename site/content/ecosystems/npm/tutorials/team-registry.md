+++
title = "Publish a scoped package"
description = "Publish through a virtual registry and install from a second project."
weight = 2
+++

Start with the `public` index from [getting started](@/ecosystems/npm/tutorials/getting-started.md). Stop the server. In
the directory containing `peryx.toml`, create a token file outside the package directory.

```shell
umask 077
openssl rand -hex 32 > npm-token
```

Keep `npm-token` out of version control. Append the following to `peryx.toml`. The hosted index accepts publishes under
`@team`. Both indexes allow anonymous downloads, so anyone who can reach the server can read the packages.

```toml
[[index]]
name = "team"
ecosystem = "npm"
hosted = true

[[index.access_token]]
name = "release"
secret_file = "npm-token"
resources = ["@team/*"]
actions = ["write"]

[[index]]
name = "npm"
ecosystem = "npm"
layers = ["team", "public"]
write_target = "team"

[index.policy]
protected_resources = ["@team/*"]
```

```shell
peryx config check -c peryx.toml
peryx serve -c peryx.toml --data-dir ./peryx-data
```

## Publish through the virtual route

In a second terminal, start in the directory containing `npm-token`. The quoted delimiter keeps the token placeholder in
`.npmrc`. npm reads its value from the environment.

```shell
export NPM_TOKEN="$(cat npm-token)"
mkdir widgets
cd widgets
printf '%s\n' '{"name":"@team/widgets","version":"1.0.0","main":"index.js"}' > package.json
printf '%s\n' 'module.exports = 42' > index.js
cat > .npmrc <<'EOF'
registry=http://127.0.0.1:4433/npm/
//127.0.0.1:4433/npm/:_authToken=${NPM_TOKEN}
EOF
npm whoami
npm publish --ignore-scripts
```

## Install without a write token

```shell
unset NPM_TOKEN
cd ..
mkdir app
cd app
npm init -y
npm config set registry http://127.0.0.1:4433/npm/ --location=project
npm install --ignore-scripts --no-audit @team/widgets@1.0.0
node -p "require('@team/widgets')"
```

The last command prints `42`. Try `npm view @team/missing`. The [protection rule](@/ecosystems/npm/reference/policy.md)
prevents the virtual route from asking the public registry for that name.
