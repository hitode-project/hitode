FROM versity/versitygw:v1.12.0@sha256:6c597c8e9f7aa4ea25ebc1c414349949d1b385a08eac84705e1ec2a876bb8158
RUN apk add --no-cache curl su-exec
COPY start.sh /opt/hitode/start.sh
ENTRYPOINT ["/bin/sh", "/opt/hitode/start.sh"]
