FROM ubuntu:26.04
RUN mkdir -p /data && chown 65532:65532 /data
COPY cetra /usr/local/bin/cetra
ENV CETRA_DATA_DIR=/data
USER 65532:65532
VOLUME ["/data"]
EXPOSE 8080 4317 4318
ENTRYPOINT ["/usr/local/bin/cetra"]
CMD ["serve"]
